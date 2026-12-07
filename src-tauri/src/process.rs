use std::time::Duration;
use sysinfo::{ProcessRefreshKind, RefreshKind, System};

fn snapshot_processes() -> Result<System, String> {
    System::new_with_specifics(
        RefreshKind::nothing().with_processes(ProcessRefreshKind::nothing()),
    )
    .map_err(|err| format!("Не удалось получить список запущенных процессов Windows: {err}"))
}

/// Проверяет, запущен ли хотя бы один процесс с указанным именем (без учета регистра).
pub fn is_process_running(process_name: &str) -> Result<bool, String> {
    let target = process_name.trim();
    if target.is_empty() {
        return Ok(false);
    }

    let system = snapshot_processes()?;
    let found = system
        .processes()
        .values()
        .any(|proc_info| proc_info.name().to_string_lossy().eq_ignore_ascii_case(target));

    Ok(found)
}

/// Завершает все процессы с указанным именем и ожидает их выхода.
pub async fn terminate_process(process_name: &str) -> Result<(), String> {
    let target = process_name.trim().to_string();
    if target.is_empty() {
        return Err("Не указано имя процесса для завершения".to_string());
    }

    let kill_failed = tokio::task::spawn_blocking({
        let target = target.clone();
        move || -> Result<bool, String> {
            let system = snapshot_processes()?;
            let mut failed = false;
            for proc_info in system.processes().values() {
                if proc_info.name().to_string_lossy().eq_ignore_ascii_case(&target)
                    && !proc_info.kill()
                {
                    failed = true;
                }
            }
            Ok(failed)
        }
    })
    .await
    .map_err(|err| format!("Сбой задачи завершения процесса {target}: {err}"))??;

    for _ in 0..20 {
        let still_running = tokio::task::spawn_blocking({
            let target = target.clone();
            move || is_process_running(&target)
        })
        .await
        .map_err(|err| format!("Сбой проверки процесса {target}: {err}"))??;

        if !still_running {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    if kill_failed {
        return Err(format!(
            "Не удалось завершить процесс {target}: недостаточно прав для закрытия программы"
        ));
    }

    Err(format!(
        "Процесс {target} не завершился вовремя. Закройте программу вручную и повторите попытку"
    ))
}
