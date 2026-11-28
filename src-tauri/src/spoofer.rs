use crate::discord::{SpoofMethod, SpoofableGame};
use crate::history::{load_history, record_played_batch};
use crate::i18n::{is_russian, pick};
use crate::rpc::DiscordRpcSession;
use crate::state::{
    ActiveGameInfo, SpooferConfig, SpooferLogEvent, SpooferStatus, SpooferStatusEvent,
    SpooferTickEvent, SpoofMode,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};
use tokio::sync::{Mutex, Notify, RwLock};

#[cfg(windows)]
static DUMMY_EXE_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/dummy.exe"));
#[cfg(not(windows))]
static DUMMY_EXE_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/dummy"));

/// Rotate farm games every 30 minutes to match Discord's activity heartbeat interval.
const FARM_ROTATE_SECS: u64 = 30 * 60;

/// Log lines carry no timestamp: the UI stamps them with the PC's local time on arrival.
pub(crate) fn log_event(app: &AppHandle, level: &str, message: &str) {
    let _ = app.emit(
        "spoofer_log",
        SpooferLogEvent {
            level: level.to_string(),
            message: message.to_string(),
        },
    );
}

fn cleanup_temp_dir(temp_dir: &Path) {
    if temp_dir.exists() {
        let _ = fs::remove_dir_all(temp_dir);
    }
}

pub fn force_kill_pid(pid: u32) {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !h.is_null() {
            TerminateProcess(h, 1);
            CloseHandle(h);
        }
    }
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
}

// Win32 Job Object sandbox
#[cfg(windows)]
struct JobObjectGuard {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl JobObjectGuard {
    fn new() -> Option<Self> {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, SetInformationJobObject, JobObjectExtendedLimitInformation,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return None;
            }

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            let res = SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );

            if res == 0 {
                windows_sys::Win32::Foundation::CloseHandle(handle);
                return None;
            }

            Some(Self { handle })
        }
    }

    fn assign_pid(&self, pid: u32) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};
        unsafe {
            let proc_h = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if !proc_h.is_null() {
                AssignProcessToJobObject(self.handle, proc_h);
                CloseHandle(proc_h);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for JobObjectGuard {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

#[cfg(windows)]
unsafe impl Send for JobObjectGuard {}
#[cfg(windows)]
unsafe impl Sync for JobObjectGuard {}

/// Picks the fixed farm set. Games sharing an exe name can't run side by side,
/// so duplicates are dropped here instead of spilling into a second batch.
fn select_farm_games(
    app: &AppHandle,
    games: Vec<SpoofableGame>,
    farm_game_ids: &[String],
) -> Vec<SpoofableGame> {
    let mut exe_basenames: HashSet<String> = HashSet::new();
    let mut selected: Vec<SpoofableGame> = Vec::new();
    let by_id: HashMap<&str, &SpoofableGame> = games.iter().map(|g| (g.id.as_str(), g)).collect();

    for id in farm_game_ids {
        let Some(game) = by_id.get(id.as_str()) else {
            continue;
        };

        if game.method == SpoofMethod::Process {
            if let Some(rel) = &game.rel_path {
                let exe_name = Path::new(rel)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_lowercase())
                    .unwrap_or_default();

                if !exe_name.is_empty() && !exe_basenames.insert(exe_name.clone()) {
                    let message = if is_russian() {
                        format!("Фарм: '{}' пропущена, файл {} уже занят другой игрой.", game.name, exe_name)
                    } else {
                        format!("Farm: skipped '{}', {} is already used by another game.", game.name, exe_name)
                    };
                    log_event(app, "warn", &message);
                    continue;
                }
            }
        }

        selected.push((*game).clone());
    }

    selected
}

pub async fn run_spoofer(
    app: AppHandle,
    all_games: Vec<SpoofableGame>,
    config: SpooferConfig,
    status_lock: Arc<RwLock<SpooferStatus>>,
    cancel_flag: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
    resume_notify: Arc<Notify>,
    active_pids: Arc<Mutex<Vec<u32>>>,
) {
    let is_farm = !config.farm_game_ids.is_empty();
    // The farm runs exactly the games the user picked, so the rotation mode does not apply
    let mode_filtered_games: Vec<SpoofableGame> = match config.spoof_mode {
        _ if is_farm => all_games,
        SpoofMode::Hybrid => all_games,
        SpoofMode::ProcessOnly => all_games
            .into_iter()
            .filter(|g| g.method == SpoofMethod::Process)
            .collect(),
        SpoofMode::RpcOnly => all_games
            .into_iter()
            .filter(|g| g.method == SpoofMethod::Rpc)
            .collect(),
    };

    let mode_filtered_games: Vec<SpoofableGame> = if config.exclude_adult {
        let before_count = mode_filtered_games.len();
        let filtered: Vec<SpoofableGame> =
            mode_filtered_games.into_iter().filter(|g| !g.adult).collect();
        let skipped = before_count - filtered.len();
        if skipped > 0 {
            let message = if is_russian() {
                format!("Пропуск {} игр 18+.", skipped)
            } else {
                format!("Skipped {} 18+ games.", skipped)
            };
            log_event(&app, "info", &message);
        }
        filtered
    } else {
        mode_filtered_games
    };

    let history = load_history();
    let mut pool: Vec<SpoofableGame> = if is_farm {
        select_farm_games(&app, mode_filtered_games, &config.farm_game_ids)
    } else if config.skip_previously_spoofed {
        let before_count = mode_filtered_games.len();
        let filtered: Vec<SpoofableGame> = mode_filtered_games
            .into_iter()
            .filter(|g| !history.contains(&g.id))
            .collect();
        let skipped = before_count - filtered.len();
        if skipped > 0 {
            let message = if is_russian() {
                format!("Пропуск {} ранее эмулированных игр из истории.", skipped)
            } else {
                format!("Skipped {} previously spoofed games from history.", skipped)
            };
            log_event(&app, "info", &message);
        }
        filtered
    } else {
        mode_filtered_games
    };

    let total_available = pool.len();
    if total_available == 0 {
        *status_lock.write().await = SpooferStatus::Finished;
        let _ = app.emit(
            "spoofer_status",
            SpooferStatusEvent {
                status: SpooferStatus::Finished,
                message: Some(
                    if is_farm {
                        pick(
                            "Выбранные для фарма игры недоступны.",
                            "The games selected for farming are unavailable.",
                        )
                    } else {
                        pick(
                            "Все доступные игры уже эмулированы согласно истории!",
                            "All available games are already spoofed according to history!",
                        )
                    }
                    .to_string(),
                ),
            },
        );
        if is_farm {
            log_event(
                &app,
                "warn",
                pick(
                    "Выбранные для фарма игры недоступны.",
                    "The games selected for farming are unavailable.",
                ),
            );
        } else {
            log_event(
                &app,
                "success",
                pick(
                    "Все игры уже были обработаны.",
                    "All games have already been processed.",
                ),
            );
        }
        return;
    }

    let target_count = if is_farm {
        total_available
    } else {
        config
            .limit
            .map(|lim| lim.min(total_available))
            .unwrap_or(total_available)
    };

    // Farm mode runs one game at a time (sequentially): Discord deduplicates concurrent
    // hours server-side, so spawning multiple games at once wastes resources.
    let batch_size = if is_farm {
        1
    } else {
        config.batch_size.clamp(1, 20)
    };

    // Initialize Win32 Job Object sandbox for orphan process protection
    #[cfg(windows)]
    let job_guard = JobObjectGuard::new();

    // Prepare temp directory for process spoofing
    let temp_root = std::env::temp_dir().join("mimic_spoofer");
    cleanup_temp_dir(&temp_root);

    if let Err(e) = fs::create_dir_all(&temp_root) {
        *status_lock.write().await = SpooferStatus::Error;
        let err_msg = if is_russian() {
            format!("Ошибка создания временной папки: {}", e)
        } else {
            format!("Failed to create the temporary folder: {}", e)
        };
        let _ = app.emit(
            "spoofer_status",
            SpooferStatusEvent {
                status: SpooferStatus::Error,
                message: Some(err_msg.clone()),
            },
        );
        log_event(&app, "error", &err_msg);
        return;
    }

    #[cfg(windows)]
    let base_dummy_path = temp_root.join("base_dummy.exe");
    #[cfg(not(windows))]
    let base_dummy_path = temp_root.join("base_dummy");

    if let Err(e) = fs::write(&base_dummy_path, DUMMY_EXE_BYTES) {
        *status_lock.write().await = SpooferStatus::Error;
        let err_msg = if is_russian() {
            format!("Не удалось создать базовый бинарный файл: {}", e)
        } else {
            format!("Failed to create the base binary file: {}", e)
        };
        let _ = app.emit(
            "spoofer_status",
            SpooferStatusEvent {
                status: SpooferStatus::Error,
                message: Some(err_msg.clone()),
            },
        );
        log_event(&app, "error", &err_msg);
        cleanup_temp_dir(&temp_root);
        return;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&base_dummy_path, fs::Permissions::from_mode(0o755));
    }

    *status_lock.write().await = SpooferStatus::Running;
    let _ = app.emit(
        "spoofer_status",
        SpooferStatusEvent {
            status: SpooferStatus::Running,
            message: None,
        },
    );

    let mode_str = match config.spoof_mode {
        SpoofMode::Hybrid => pick("Гибридный (Процессы + RPC)", "Hybrid (processes + RPC)"),
        SpoofMode::ProcessOnly => pick("Только процессы (.exe)", "Native processes only"),
        SpoofMode::RpcOnly => pick("Остальные (Discord IPC/RPC)", "Other (Discord IPC/RPC)"),
    };

    let start_message = if is_farm {
        if total_available == 1 {
            if is_russian() {
                format!("Старт фарма: 1 игра ({}).", pool[0].name)
            } else {
                format!("Farm started: 1 game ({}).", pool[0].name)
            }
        } else if is_russian() {
            format!(
                "Старт фарма: {} игр по очереди (смена каждые 30 мин).",
                total_available
            )
        } else {
            format!(
                "Farm started: {} games sequentially (rotating every 30 min).",
                total_available
            )
        }
    } else if is_russian() {
        format!(
            "Старт mimic: режим {}, цель {} игр, батч {}, удержание {} сек",
            mode_str, target_count, batch_size, config.hold_duration_secs
        )
    } else {
        format!(
            "mimic started: mode {}, target {} games, batch {}, hold {} sec",
            mode_str, target_count, batch_size, config.hold_duration_secs
        )
    };
    log_event(&app, "info", &start_message);

    let start_time = Instant::now();
    let farm_total_limit = if is_farm {
        config.farm_duration_secs.map(Duration::from_secs)
    } else {
        None
    };
    let mut farm_active_elapsed = Duration::ZERO;
    let mut farm_index = 0usize;
    let mut consecutive_farm_failures = 0usize;
    let mut processed_count = 0usize;
    let mut succeeded_count = 0usize;
    let mut failed_count = 0usize;
    let mut batch_counter = 0usize;

    while if is_farm {
        !pool.is_empty() && farm_total_limit.map_or(true, |limit| farm_active_elapsed < limit)
    } else {
        processed_count < target_count && !pool.is_empty()
    } {
        if cancel_flag.load(Ordering::SeqCst) {
            log_event(
                &app,
                "warn",
                pick(
                    "Процесс остановлен пользователем.",
                    "Stopped by the user.",
                ),
            );
            break;
        }

        // Smart Cooldown Manager
        if !is_farm && config.cooldown_enabled && batch_counter > 0 && batch_counter % config.cooldown_every_n_batches == 0 {
            let cooldown_message = if is_russian() {
                format!(
                    "Кулдаун: пауза {} сек для защиты от рейтлимитов Discord...",
                    config.cooldown_seconds
                )
            } else {
                format!(
                    "Cooldown: pausing {} sec to avoid Discord rate limits...",
                    config.cooldown_seconds
                )
            };
            log_event(&app, "info", &cooldown_message);
            let cd_start = Instant::now();
            let cd_duration = Duration::from_secs(config.cooldown_seconds);
            while cd_start.elapsed() < cd_duration {
                if cancel_flag.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            if cancel_flag.load(Ordering::SeqCst) {
                break;
            }
            log_event(
                &app,
                "info",
                pick(
                    "Кулдаун завершен, продолжение работы.",
                    "Cooldown finished, resuming.",
                ),
            );
        }

        // Check pause
        if pause_flag.load(Ordering::SeqCst) {
            *status_lock.write().await = SpooferStatus::Paused;
            let _ = app.emit(
                "spoofer_status",
                SpooferStatusEvent {
                    status: SpooferStatus::Paused,
                    message: None,
                },
            );
            log_event(
                &app,
                "warn",
                pick("Пауза. Ожидание возобновления...", "Paused. Waiting to resume..."),
            );
            resume_notify.notified().await;
            if cancel_flag.load(Ordering::SeqCst) {
                break;
            }
            *status_lock.write().await = SpooferStatus::Running;
            let _ = app.emit(
                "spoofer_status",
                SpooferStatusEvent {
                    status: SpooferStatus::Running,
                    message: None,
                },
            );
            log_event(
                &app,
                "info",
                pick("Продолжение работы.", "Resuming."),
            );
        }

        let mut current_batch: Vec<SpoofableGame> = Vec::new();
        let current_farm_pos = if is_farm {
            let pos = farm_index;
            current_batch.push(pool[farm_index].clone());
            farm_index = (farm_index + 1) % pool.len();
            pos + 1
        } else {
            let mut active_exe_basenames: HashSet<String> = HashSet::new();
            let mut indices_to_remove: Vec<usize> = Vec::new();

            for (idx, game) in pool.iter().enumerate() {
                if current_batch.len() >= batch_size || (processed_count + current_batch.len()) >= target_count {
                    break;
                }

                if game.method == SpoofMethod::Process {
                    if let Some(rel) = &game.rel_path {
                        let exe_name = Path::new(rel)
                            .file_name()
                            .map(|s| s.to_string_lossy().to_lowercase())
                            .unwrap_or_default();

                        if !exe_name.is_empty() && active_exe_basenames.contains(&exe_name) {
                            continue;
                        }

                        active_exe_basenames.insert(exe_name);
                    }
                }

                current_batch.push(game.clone());
                indices_to_remove.push(idx);
            }

            for idx in indices_to_remove.into_iter().rev() {
                pool.swap_remove(idx);
            }
            0
        };

        if current_batch.is_empty() {
            break;
        }

        batch_counter += 1;

        {
            let mut pids_guard = active_pids.lock().await;
            pids_guard.clear();
        }

        let mut spawned_processes: Vec<(Child, SpoofableGame, PathBuf)> = Vec::new();
        let mut active_rpc_sessions: Vec<DiscordRpcSession> = Vec::new();
        let mut active_batch_info: Vec<ActiveGameInfo> = Vec::new();

        let batch_start_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        for game in &current_batch {
            if game.method == SpoofMethod::Process && game.rel_path.is_some() {
                let rel = game.rel_path.as_ref().unwrap();
                let target_exe_path = temp_root.join(rel);

                if let Some(parent) = target_exe_path.parent() {
                    let _ = fs::create_dir_all(parent);
                }

                if !target_exe_path.exists() {
                    if fs::hard_link(&base_dummy_path, &target_exe_path).is_err() {
                        let _ = fs::copy(&base_dummy_path, &target_exe_path);
                    }
                }

                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&target_exe_path, fs::Permissions::from_mode(0o755));
                }

                let mut cmd = Command::new(&target_exe_path);
                cmd.arg(&game.name);

                if let Some(args) = &game.arguments {
                    for arg in args.split_whitespace() {
                        cmd.arg(arg);
                    }
                }

                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    cmd.creation_flags(0x00004000);
                }

                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt;
                    unsafe {
                        cmd.pre_exec(|| {
                            libc::prctl(1, libc::SIGKILL, 0, 0, 0);
                            Ok(())
                        });
                    }
                }

                match cmd.spawn() {
                    Ok(child) => {
                        let pid = child.id();
                        succeeded_count += 1;

                        #[cfg(windows)]
                        if let Some(guard) = &job_guard {
                            guard.assign_pid(pid);
                        }

                        {
                            let mut pids_guard = active_pids.lock().await;
                            pids_guard.push(pid);
                        }

                        active_batch_info.push(ActiveGameInfo {
                            id: game.id.clone(),
                            name: game.name.clone(),
                            executable: Some(rel.clone()),
                            pid: Some(pid),
                            icon_hash: game.icon_hash.clone(),
                            method: "process".to_string(),
                        });
                        spawned_processes.push((child, game.clone(), target_exe_path));
                    }
                    Err(e) => {
                        failed_count += 1;
                        let message = if is_russian() {
                            format!("Не удалось запустить процесс '{}': {}", game.name, e)
                        } else {
                            format!("Failed to launch process '{}': {}", game.name, e)
                        };
                        log_event(&app, "warn", &message);
                    }
                }
            } else {
                // RPC / Console / SDK game: spoof via local Discord IPC socket
                match DiscordRpcSession::connect(&game.id).await {
                    Ok(mut session) => {
                        let current_pid = std::process::id();
                        if let Err(e) = session.set_activity(&game.name, batch_start_ms, current_pid).await {
                            failed_count += 1;
                            let message = if is_russian() {
                                format!("Ошибка установки RPC для '{}': {}", game.name, e)
                            } else {
                                format!("Failed to set RPC activity for '{}': {}", game.name, e)
                            };
                            log_event(&app, "warn", &message);
                        } else {
                            succeeded_count += 1;
                            active_batch_info.push(ActiveGameInfo {
                                id: game.id.clone(),
                                name: game.name.clone(),
                                executable: None,
                                pid: None,
                                icon_hash: game.icon_hash.clone(),
                                method: "rpc".to_string(),
                            });
                            active_rpc_sessions.push(session);
                        }
                    }
                    Err(e) => {
                        failed_count += 1;
                        let message = if is_russian() {
                            format!("RPC пайп недоступен для '{}': {}", game.name, e)
                        } else {
                            format!("RPC pipe unavailable for '{}': {}", game.name, e)
                        };
                        log_event(&app, "warn", &message);
                    }
                }
            }

            tokio::time::sleep(Duration::from_millis(40)).await;
        }

        // Calculate holding duration with optional organic jitter
        let hold_secs = if config.jitter_enabled {
            let jitter = (batch_counter % 3) as u64 + 1;
            config.hold_duration_secs + jitter
        } else {
            config.hold_duration_secs
        };
        let hold_duration = if is_farm {
            let remaining_total = farm_total_limit.map(|limit| limit.saturating_sub(farm_active_elapsed));
            if pool.len() <= 1 {
                remaining_total
            } else {
                let slice = Duration::from_secs(FARM_ROTATE_SECS);
                Some(remaining_total.map_or(slice, |rem| rem.min(slice)))
            }
        } else {
            Some(Duration::from_secs(hold_secs.clamp(3, 3600)))
        };

        // Emit spoofer tick event
        let elapsed_secs = start_time.elapsed().as_secs();
        let games_done = processed_count;
        let games_per_sec = if elapsed_secs > 0 {
            games_done as f64 / elapsed_secs as f64
        } else {
            0.0
        };
        let remaining_games = target_count.saturating_sub(games_done);
        let estimated_remaining_secs = if games_per_sec > 0.0 {
            (remaining_games as f64 / games_per_sec) as u64
        } else {
            (remaining_games as u64 / batch_size as u64) * config.hold_duration_secs
        };

        let _ = app.emit(
            "spoofer_tick",
            SpooferTickEvent {
                current_index: if is_farm { current_farm_pos } else { processed_count },
                total_games: target_count,
                active_batch: active_batch_info.clone(),
                elapsed_secs: if is_farm {
                    farm_active_elapsed.as_secs()
                } else {
                    elapsed_secs
                },
                estimated_remaining_secs: if is_farm {
                    farm_total_limit
                        .map_or(0, |limit| limit.saturating_sub(farm_active_elapsed).as_secs())
                } else {
                    estimated_remaining_secs
                },
                games_per_minute: games_per_sec * 60.0,
                succeeded_count,
                failed_count,
            },
        );

        let batch_titles: Vec<String> = current_batch
            .iter()
            .map(|g| {
                if g.method == SpoofMethod::Process {
                    format!("{} [exe]", g.name)
                } else {
                    format!("{} [rpc]", g.name)
                }
            })
            .collect();

        let batch_message = if is_farm {
            if is_russian() {
                format!(
                    "Фарм ({}/{}): {}",
                    current_farm_pos,
                    total_available,
                    batch_titles.join(", ")
                )
            } else {
                format!(
                    "Farming ({}/{}): {}",
                    current_farm_pos,
                    total_available,
                    batch_titles.join(", ")
                )
            }
        } else if is_russian() {
            format!(
                "Активный батч ({}/{}): {}",
                processed_count + current_batch.len(),
                target_count,
                batch_titles.join(", ")
            )
        } else {
            format!(
                "Active batch ({}/{}): {}",
                processed_count + current_batch.len(),
                target_count,
                batch_titles.join(", ")
            )
        };
        log_event(&app, "info", &batch_message);

        // Hold processes and RPC sessions for the duration
        let mut hold_start = Instant::now();
        let mut last_farm_tick = Instant::now();
        let farm_launch_failed = is_farm && spawned_processes.is_empty() && active_rpc_sessions.is_empty();
        while !farm_launch_failed && hold_duration.map_or(true, |limit| hold_start.elapsed() < limit) {
            if cancel_flag.load(Ordering::SeqCst) {
                break;
            }

            // A farm can run for hours: keep the timer live and report games that died.
            if is_farm && last_farm_tick.elapsed() >= Duration::from_secs(1) {
                last_farm_tick = Instant::now();

                spawned_processes.retain_mut(|(child, game, _)| {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        let message = if is_russian() {
                            format!("Фарм: процесс '{}' завершился, часы по этой игре не идут.", game.name)
                        } else {
                            format!("Farm: the process for '{}' exited, this game is no longer counted.", game.name)
                        };
                        log_event(&app, "warn", &message);
                        active_batch_info.retain(|info| info.id != game.id);
                        false
                    } else {
                        true
                    }
                });

                let total_held = farm_active_elapsed + hold_start.elapsed();
                let _ = app.emit(
                    "spoofer_tick",
                    SpooferTickEvent {
                        current_index: current_farm_pos,
                        total_games: target_count,
                        active_batch: active_batch_info.clone(),
                        elapsed_secs: total_held.as_secs(),
                        estimated_remaining_secs: farm_total_limit
                            .map_or(0, |limit| limit.saturating_sub(total_held).as_secs()),
                        games_per_minute: 0.0,
                        succeeded_count,
                        failed_count,
                    },
                );

                if active_batch_info.is_empty() {
                    break;
                }
            }

            if pause_flag.load(Ordering::SeqCst) {
                *status_lock.write().await = SpooferStatus::Paused;
                let _ = app.emit(
                    "spoofer_status",
                    SpooferStatusEvent {
                        status: SpooferStatus::Paused,
                        message: None,
                    },
                );
                log_event(
                    &app,
                    "warn",
                    pick("Пауза в текущем батче.", "Paused inside the current batch."),
                );
                let pause_start = Instant::now();
                resume_notify.notified().await;
                if cancel_flag.load(Ordering::SeqCst) {
                    break;
                }
                hold_start += pause_start.elapsed();
                *status_lock.write().await = SpooferStatus::Running;
                let _ = app.emit(
                    "spoofer_status",
                    SpooferStatusEvent {
                        status: SpooferStatus::Running,
                        message: None,
                    },
                );
                log_event(
                &app,
                "info",
                pick("Продолжение работы.", "Resuming."),
            );
            }

            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // Cleanup spawned child processes and temporary files
        for (mut child, _game, exe_path) in spawned_processes {
            let pid = child.id();
            force_kill_pid(pid);
            let _ = child.kill();
            let _ = child.wait();

            let _ = fs::remove_file(&exe_path);
            if let Some(parent) = exe_path.parent() {
                if parent != temp_root {
                    let _ = fs::remove_dir(parent);
                }
            }
        }

        // Close RPC sessions
        let cur_pid = std::process::id();
        for mut session in active_rpc_sessions {
            let _ = session.clear_activity(cur_pid).await;
            session.close().await;
        }

        {
            let mut pids_guard = active_pids.lock().await;
            pids_guard.clear();
        }

        // Record completed batch in persistent history (farm games stay available for normal runs)
        if !is_farm && !cancel_flag.load(Ordering::SeqCst) {
            // Games that failed to start are left out so they are retried next time
            let batch_ids: Vec<String> = active_batch_info.iter().map(|g| g.id.clone()).collect();
            record_played_batch(&batch_ids);
        }

        processed_count += current_batch.len();
        if is_farm {
            farm_active_elapsed += hold_start.elapsed();
            if farm_launch_failed {
                consecutive_farm_failures += 1;
            } else {
                consecutive_farm_failures = 0;
            }
        }

        let farm_exhausted = is_farm && consecutive_farm_failures >= pool.len();
        let has_more_work = if is_farm {
            !farm_exhausted
                && farm_total_limit.map_or(true, |limit| farm_active_elapsed < limit)
                && !(pool.len() <= 1 && active_batch_info.is_empty())
        } else {
            processed_count < target_count && !pool.is_empty()
        };

        // Brief breather between batches to let the OS process table and Discord process watcher settle cleanly
        if !cancel_flag.load(Ordering::SeqCst) && has_more_work {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        let elapsed_secs = start_time.elapsed().as_secs();
        let games_done = processed_count;
        let games_per_sec = if elapsed_secs > 0 {
            games_done as f64 / elapsed_secs as f64
        } else {
            0.0
        };
        let remaining_games = target_count.saturating_sub(games_done);
        let fallback_secs = if batch_size > 0 {
            let batches_left = (remaining_games + batch_size - 1) / batch_size;
            batches_left as u64 * config.hold_duration_secs
        } else {
            0
        };
        let estimated_remaining_secs = if games_per_sec > 0.0 {
            (remaining_games as f64 / games_per_sec) as u64
        } else {
            fallback_secs
        };

        let _ = app.emit(
            "spoofer_tick",
            SpooferTickEvent {
                current_index: if is_farm { current_farm_pos } else { processed_count },
                total_games: target_count,
                active_batch: Vec::new(),
                elapsed_secs: if is_farm {
                    farm_active_elapsed.as_secs()
                } else {
                    elapsed_secs
                },
                estimated_remaining_secs: if is_farm {
                    farm_total_limit
                        .map_or(0, |limit| limit.saturating_sub(farm_active_elapsed).as_secs())
                } else {
                    estimated_remaining_secs
                },
                games_per_minute: games_per_sec * 60.0,
                succeeded_count,
                failed_count,
            },
        );

        if cancel_flag.load(Ordering::SeqCst)
            || (is_farm && (farm_exhausted || (pool.len() <= 1 && active_batch_info.is_empty())))
        {
            break;
        }
    }

    cleanup_temp_dir(&temp_root);

    let final_status = if cancel_flag.load(Ordering::SeqCst) {
        SpooferStatus::Idle
    } else {
        SpooferStatus::Finished
    };

    *status_lock.write().await = final_status;
    let _ = app.emit(
        "spoofer_status",
        SpooferStatusEvent {
            status: final_status,
            message: None,
        },
    );

    let total_elapsed = start_time.elapsed().as_secs();
    if is_farm {
        let message = if is_russian() {
            format!("Фарм завершён: {} сессий, {} сек.", processed_count, total_elapsed)
        } else {
            format!("Farm finished: {} sessions, {} sec.", processed_count, total_elapsed)
        };
        log_event(&app, "info", &message);
    } else if final_status == SpooferStatus::Finished {
        let message = if is_russian() {
            format!(
                "Эмуляция {} игр успешно завершена за {} сек! Прогресс сохранен в истории.",
                processed_count, total_elapsed
            )
        } else {
            format!(
                "Spoofed {} games in {} sec! Progress saved to history.",
                processed_count, total_elapsed
            )
        };
        log_event(&app, "success", &message);
    } else {
        let message = if is_russian() {
            format!(
                "Работа остановлена. Обработано {} игр за {} сек.",
                processed_count, total_elapsed
            )
        } else {
            format!(
                "Stopped. Processed {} games in {} sec.",
                processed_count, total_elapsed
            )
        };
        log_event(&app, "info", &message);
    }
}
