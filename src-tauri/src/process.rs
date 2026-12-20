use std::time::Duration;
use sysinfo::{ProcessRefreshKind, RefreshKind, System};

fn snapshot_processes() -> Result<System, String> {
    System::new_with_specifics(
        RefreshKind::nothing().with_processes(ProcessRefreshKind::nothing()),
    )
    .map_err(|err| format!("Не удалось получить список запущенных процессов Windows: {err}"))
}

/// Возвращает список запущенных процессов из переданного перечня (без дублей и без учета регистра).
pub fn find_running_processes(process_names: &[String]) -> Result<Vec<String>, String> {
    let targets: Vec<String> = process_names
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if targets.is_empty() {
        return Ok(Vec::new());
    }

    let system = snapshot_processes()?;
    let mut found = Vec::new();
    for target in targets {
        let is_running = system
            .processes()
            .values()
            .any(|proc_info| proc_info.name().to_string_lossy().eq_ignore_ascii_case(&target));
        if is_running {
            found.push(target);
        }
    }

    Ok(found)
}

/// Завершает все процессы с указанными именами и ожидает их выхода.
pub async fn terminate_processes(process_names: &[String]) -> Result<(), String> {
    let targets: Vec<String> = process_names
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if targets.is_empty() {
        return Err("Не указано имя процесса для завершения".to_string());
    }

    let targets_label = targets.join(", ");
    let kill_failed = tokio::task::spawn_blocking({
        let targets = targets.clone();
        move || -> Result<bool, String> {
            let system = snapshot_processes()?;
            let mut failed = false;
            for proc_info in system.processes().values() {
                let proc_name = proc_info.name().to_string_lossy();
                if targets.iter().any(|t| proc_name.eq_ignore_ascii_case(t)) && !proc_info.kill() {
                    failed = true;
                }
            }
            Ok(failed)
        }
    })
    .await
    .map_err(|err| format!("Сбой задачи завершения процесса {targets_label}: {err}"))??;

    for _ in 0..20 {
        let still_running = tokio::task::spawn_blocking({
            let targets = targets.clone();
            move || find_running_processes(&targets)
        })
        .await
        .map_err(|err| format!("Сбой проверки процессов {targets_label}: {err}"))??;

        if still_running.is_empty() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    if kill_failed {
        return Err(format!(
            "Не удалось завершить процесс(ы) {targets_label}: недостаточно прав для закрытия программы"
        ));
    }

    Err(format!(
        "Процесс(ы) {targets_label} не завершились вовремя. Закройте программу вручную и повторите попытку"
    ))
}
