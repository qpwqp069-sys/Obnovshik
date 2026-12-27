use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System, UpdateKind};

const TERMINATE_POLL_ATTEMPTS: usize = 25;
const TERMINATE_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Область поиска и завершения процессов: обычные уникальные имена (`process_names`)
/// и общие/разделяемые имена (`scoped_process_names`), которые сопоставляются строго внутри `install_dir`.
#[derive(Debug, Clone, Default)]
pub struct ProcessMatchScope {
    pub process_names: Vec<String>,
    pub scoped_process_names: Vec<String>,
    pub install_dir: Option<PathBuf>,
}

struct NormalizedScope {
    process_names: Vec<(String, String)>,
    scoped_process_names: Vec<(String, String)>,
    install_dir: Option<PathBuf>,
}

impl NormalizedScope {
    fn from_scope(scope: &ProcessMatchScope) -> Self {
        let process_names = dedup_process_names(&scope.process_names);
        let scoped_process_names = dedup_process_names(&scope.scoped_process_names);
        let install_dir = scope
            .install_dir
            .as_ref()
            .filter(|dir| !normalize_dir_for_compare(dir).is_empty())
            .cloned();

        Self {
            process_names,
            scoped_process_names,
            install_dir,
        }
    }

    fn has_active_scoped_names(&self) -> bool {
        self.install_dir.is_some() && !self.scoped_process_names.is_empty()
    }

    fn refresh_kind(&self) -> ProcessRefreshKind {
        if self.has_active_scoped_names() {
            ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet)
        } else {
            ProcessRefreshKind::nothing()
        }
    }

    fn all_input_empty(&self) -> bool {
        self.process_names.is_empty() && self.scoped_process_names.is_empty()
    }

    fn label(&self) -> String {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (display, lower) in self
            .process_names
            .iter()
            .chain(self.scoped_process_names.iter())
        {
            if seen.insert(lower.clone()) {
                out.push(display.clone());
            }
        }
        out.join(", ")
    }
}

fn dedup_process_names(names: &[String]) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in names {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_lowercase();
        if seen.insert(lower.clone()) {
            out.push((trimmed.to_string(), lower));
        }
    }
    out
}

fn strip_local_verbatim_prefix(path: &str) -> Option<&str> {
    if path.starts_with(r"\\?\UNC\") || path.starts_with(r"\\?\unc\") {
        return None;
    }
    Some(path.strip_prefix(r"\\?\").unwrap_or(path))
}

fn normalize_dir_for_compare(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Some(stripped_verbatim) = strip_local_verbatim_prefix(trimmed) else {
        return String::new();
    };
    let replaced = stripped_verbatim.replace('/', "\\");
    if replaced.starts_with(r"\\") {
        return String::new();
    }

    let mut stack: Vec<String> = Vec::new();
    let mut prefix: Option<String> = None;
    for comp in Path::new(&replaced).components() {
        match comp {
            Component::Prefix(p) => {
                prefix = Some(p.as_os_str().to_string_lossy().to_lowercase());
            }
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                let _ = stack.pop();
            }
            Component::Normal(part) => {
                let seg = part.to_string_lossy().to_lowercase();
                if !seg.is_empty() {
                    stack.push(seg);
                }
            }
        }
    }

    let mut out = String::new();
    if let Some(p) = prefix {
        out.push_str(&p);
    }
    for seg in stack {
        if !out.is_empty() && !out.ends_with('\\') {
            out.push('\\');
        }
        out.push_str(&seg);
    }

    out.trim_end_matches('\\').to_string()
}

/// Проверяет, что `exe_path` находится строго внутри `install_dir`
/// (с нормализацией `\\?\`, `/`, `\`, `.`/`..`, Unicode-регистра и границы каталога).
fn is_path_inside_install_dir(exe_path: &Path, install_dir: &Path) -> bool {
    let norm_dir = normalize_dir_for_compare(install_dir);
    let norm_exe = normalize_dir_for_compare(exe_path);
    if norm_dir.is_empty() || norm_exe.is_empty() {
        return false;
    }

    // Запрещаем использовать корень диска вроде `C:\` как границу совпадения процессов.
    let dir_bytes = norm_dir.as_bytes();
    if dir_bytes.len() == 2 && dir_bytes[0].is_ascii_alphabetic() && dir_bytes[1] == b':' {
        return false;
    }

    norm_exe != norm_dir && norm_exe.starts_with(&format!("{norm_dir}\\"))
}

fn matches_scoped_process(
    proc_name: &str,
    proc_exe: Option<&Path>,
    target_lower: &str,
    install_dir: Option<&Path>,
) -> bool {
    let Some(dir) = install_dir else {
        return false;
    };
    let Some(exe) = proc_exe else {
        return false;
    };
    proc_name.to_lowercase() == target_lower && is_path_inside_install_dir(exe, dir)
}

fn create_process_system(refresh_kind: ProcessRefreshKind) -> Result<System, String> {
    System::new_with_specifics(RefreshKind::nothing().with_processes(refresh_kind))
        .map_err(|err| format!("Не удалось получить список запущенных процессов Windows: {err}"))
}

fn collect_running_names(system: &System, scope: &NormalizedScope) -> Vec<String> {
    let mut seen_out = HashSet::new();
    let mut found = Vec::new();

    for (display, lower) in &scope.process_names {
        let is_running = system
            .processes()
            .values()
            .any(|proc_info| proc_info.name().to_string_lossy().to_lowercase() == *lower);
        if is_running && seen_out.insert(lower.clone()) {
            found.push(display.clone());
        }
    }

    if let Some(dir) = scope.install_dir.as_deref() {
        for (display, lower) in &scope.scoped_process_names {
            let is_running = system.processes().values().any(|proc_info| {
                let proc_name = proc_info.name().to_string_lossy();
                matches_scoped_process(&proc_name, proc_info.exe(), lower, Some(dir))
            });
            if is_running && seen_out.insert(lower.clone()) {
                found.push(display.clone());
            }
        }
    }

    found
}

fn matching_pids(system: &System, scope: &NormalizedScope) -> Vec<Pid> {
    let mut pids = Vec::new();
    let install_dir = scope.install_dir.as_deref();

    for (pid, proc_info) in system.processes() {
        let proc_name = proc_info.name().to_string_lossy();
        let proc_lower = proc_name.to_lowercase();

        let matches_direct = scope
            .process_names
            .iter()
            .any(|(_, target_lower)| proc_lower == *target_lower);
        let matches_scoped = !matches_direct
            && scope.scoped_process_names.iter().any(|(_, target_lower)| {
                matches_scoped_process(&proc_name, proc_info.exe(), target_lower, install_dir)
            });

        if matches_direct || matches_scoped {
            pids.push(*pid);
        }
    }

    pids
}

/// Возвращает список запущенных процессов в заданной области (без дублей и без учёта регистра).
/// Имена из `scoped_process_names` засчитываются только если `install_dir` задан (`Some`)
/// и путь к исполняемому файлу процесса находится строго внутри `install_dir`.
pub fn find_running_processes_scoped(scope: &ProcessMatchScope) -> Result<Vec<String>, String> {
    let norm = NormalizedScope::from_scope(scope);
    if norm.process_names.is_empty() && !norm.has_active_scoped_names() {
        return Ok(Vec::new());
    }

    let system = create_process_system(norm.refresh_kind())?;
    Ok(collect_running_names(&system, &norm))
}

/// Жёстко завершает процессы, попадающие в `scope`, повторно проверяет respawn и отслеживает,
/// какие PID действительно отказались завершаться и остались живыми после таймаута.
pub async fn terminate_processes_scoped(scope: &ProcessMatchScope) -> Result<(), String> {
    let norm = NormalizedScope::from_scope(scope);
    if norm.all_input_empty() {
        return Err("Не указано имя процесса для завершения".to_string());
    }
    if norm.process_names.is_empty() && !norm.has_active_scoped_names() {
        return Ok(());
    }

    let targets_label = norm.label();
    let refresh_kind = norm.refresh_kind();
    let scope_owned = scope.clone();

    let (mut system, mut failed_pids, initial_running) = tokio::task::spawn_blocking({
        let scope_owned = scope_owned.clone();
        move || -> Result<(System, HashSet<Pid>, Vec<String>), String> {
            let norm = NormalizedScope::from_scope(&scope_owned);
            let system = create_process_system(refresh_kind)?;
            let pids = matching_pids(&system, &norm);
            let mut failed = HashSet::new();
            let mut matched_any = false;

            for pid in pids {
                matched_any = true;
                if let Some(proc_info) = system.process(pid) {
                    if !proc_info.kill() {
                        failed.insert(pid);
                    }
                }
            }

            let running = if matched_any {
                collect_running_names(&system, &norm)
            } else {
                Vec::new()
            };
            Ok((system, failed, running))
        }
    })
    .await
    .map_err(|err| format!("Сбой задачи завершения процесса {targets_label}: {err}"))??;

    if initial_running.is_empty() {
        return Ok(());
    }

    for _ in 0..TERMINATE_POLL_ATTEMPTS {
        tokio::time::sleep(TERMINATE_POLL_INTERVAL).await;

        let step = tokio::task::spawn_blocking({
            let scope_owned = scope_owned.clone();
            move || {
                let norm = NormalizedScope::from_scope(&scope_owned);
                system.refresh_processes_specifics(
                    ProcessesToUpdate::All,
                    true,
                    refresh_kind,
                );

                // Если процесс завершился сам между итерациями, он больше не считается ошибкой.
                failed_pids.retain(|pid| system.process(*pid).is_some());

                let pids = matching_pids(&system, &norm);
                if pids.is_empty() {
                    return (system, failed_pids, Vec::new());
                }

                for pid in pids {
                    if let Some(proc_info) = system.process(pid) {
                        if proc_info.kill() {
                            failed_pids.remove(&pid);
                        } else {
                            failed_pids.insert(pid);
                        }
                    }
                }

                let still_running = collect_running_names(&system, &norm);
                (system, failed_pids, still_running)
            }
        })
        .await
        .map_err(|err| format!("Сбой проверки процессов {targets_label}: {err}"))?;

        system = step.0;
        failed_pids = step.1;
        if step.2.is_empty() {
            return Ok(());
        }
    }

    // Финальная очистка PID, успевших завершиться к последнему моменту.
    let final_check = tokio::task::spawn_blocking({
        let scope_owned = scope_owned.clone();
        move || {
            let norm = NormalizedScope::from_scope(&scope_owned);
            system.refresh_processes_specifics(ProcessesToUpdate::All, true, refresh_kind);
            failed_pids.retain(|pid| system.process(*pid).is_some());
            let still_running = collect_running_names(&system, &norm);
            (still_running, !failed_pids.is_empty())
        }
    })
    .await
    .map_err(|err| format!("Сбой финальной проверки процессов {targets_label}: {err}"))?;

    if final_check.0.is_empty() {
        return Ok(());
    }
    if final_check.1 {
        return Err(format!(
            "Не удалось завершить процесс(ы) {targets_label}: недостаточно прав для закрытия программы"
        ));
    }

    Err(format!(
        "Процесс(ы) {targets_label} не завершились вовремя. Закройте программу вручную и повторите попытку"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deduplicates_process_names_case_insensitively() {
        let deduped = dedup_process_names(&[
            "Git.exe".to_string(),
            "  git.exe ".to_string(),
            "".to_string(),
            "bash.exe".to_string(),
            "BASH.EXE".to_string(),
            "Программа.exe".to_string(),
            "программа.exe".to_string(),
        ]);
        assert_eq!(deduped.len(), 3);
        assert_eq!(deduped[0].0, "Git.exe");
        assert_eq!(deduped[1].0, "bash.exe");
        assert_eq!(deduped[2].0, "Программа.exe");
    }

    #[test]
    fn checks_path_inside_install_dir_with_boundaries_verbatim_and_cyrillic() {
        assert!(is_path_inside_install_dir(
            Path::new(r"\\?\C:\Program Files\Git\usr\bin\bash.exe"),
            Path::new(r"C:/program files/git/")
        ));
        assert!(is_path_inside_install_dir(
            Path::new(r"C:\Users\пользователь\App\bin\helper.exe"),
            Path::new(r"C:\Users\Пользователь\App")
        ));
        assert!(!is_path_inside_install_dir(
            Path::new(r"C:\Git2\bin\bash.exe"),
            Path::new(r"C:\Git")
        ));
        assert!(!is_path_inside_install_dir(
            Path::new(r"C:\Git\..\Git2\bin\bash.exe"),
            Path::new(r"C:\Git")
        ));
        assert!(!is_path_inside_install_dir(
            Path::new(r"C:\Git\bash.exe"),
            Path::new(r"C:\")
        ));
    }

    #[test]
    fn scoped_names_never_match_without_install_dir_or_foreign_paths() {
        let git_dir = Path::new(r"C:\Program Files\Git");
        assert!(!matches_scoped_process(
            "ssh-agent.exe",
            Some(Path::new(r"C:\Windows\System32\OpenSSH\ssh-agent.exe")),
            "ssh-agent.exe",
            None
        ));
        assert!(!matches_scoped_process(
            "ssh-agent.exe",
            Some(Path::new(r"C:\Windows\System32\OpenSSH\ssh-agent.exe")),
            "ssh-agent.exe",
            Some(git_dir)
        ));
        assert!(!matches_scoped_process(
            "bash.exe",
            Some(Path::new(r"C:\msys64\usr\bin\bash.exe")),
            "bash.exe",
            Some(git_dir)
        ));
        assert!(!matches_scoped_process(
            "bash.exe",
            None,
            "bash.exe",
            Some(git_dir)
        ));
        assert!(matches_scoped_process(
            "bash.exe",
            Some(Path::new(r"C:\Program Files\Git\usr\bin\bash.exe")),
            "bash.exe",
            Some(git_dir)
        ));
    }
}
