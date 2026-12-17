//! pi-famulus — process management daemon for pi-famulus.
//! `daemon` runs the manager; `relay serve` runs a separate relay process.

use pi_famulus::*;
use cli::{Cli, Sub};

fn main() {
    // This executable is the daemon binary: clients in this process start
    // the manager from it. Before anything that can connect.
    daemon_binary::declare(Some(daemon_binary::DaemonBinary::ThisExecutable));
    // `__run` is every task's process-group leader (`runner`): plain
    // threads, no async runtime, and not a user-facing subcommand.
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("__run") => {
            let command = args.next().unwrap_or_default();
            std::process::exit(runner::main(std::ffi::OsStr::new(&command)));
        }
        Some("__intercom_alias") => {
            std::process::exit(intercom::native::alias_main(args.collect()));
        }
        Some("__rpc") => {
            std::process::exit(rpc_child::main(args.collect()));
        }
        // An in-place upgrade asks the new binary this before exec'ing it.
        Some(handover::CHECK_ARG) => {
            println!("{}", handover::check_line());
            std::process::exit(0);
        }
        _ => {}
    }
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    // Resource benchmarks only: how long idle blocking threads linger (tokio's
    // default is 10s), so a handle measurement need not wait that out to tell
    // a leak from a pooled thread. Unset in normal use.
    if let Some(ms) = std::env::var("PI_FAMULUS_BLOCKING_KEEP_ALIVE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        builder.thread_keep_alive(std::time::Duration::from_millis(ms));
    }
    let rt = builder.build().expect("tokio runtime");
    rt.block_on(async_main());
}

async fn async_main() {
    let cli = Cli::parse();
    let home = lifecycle::resolve_home(cli.home.as_deref());
    let pager = if !cli.no_pager && cli.cmd.pages() {
        pager::start()
    } else {
        None
    };
    let code = match cli.cmd {
        Sub::Relay { action } => match action {
            cli::RelayAction::Serve {
                config,
                dir,
                bind,
                roots,
                plaintext_endpoints,
            } => run_client(relay::serve_with_options(
                &home,
                relay::RelayServeOptions {
                    config,
                    dir,
                    bind,
                    roots,
                    plaintext_endpoints,
                },
            ))
            .await,
            cli::RelayAction::Init { dir, bind, roots } => {
                match relay::init_relay(&home, dir.as_deref(), bind.as_deref(), &roots) {
                    Ok(text) => {
                        out::line(&text);
                        0
                    }
                    Err(e) => {
                        eprintln!("pi-famulus: {e}");
                        1
                    }
                }
            }
            cli::RelayAction::Root { action } => {
                let res = match action {
                    cli::RelayRootAction::List { dir } => {
                        relay::manage_roots(&home, dir.as_deref(), "ls", None, None)
                    }
                    cli::RelayRootAction::Add { spec, tenant, dir } => relay::manage_roots(
                        &home,
                        dir.as_deref(),
                        "add",
                        Some(&spec),
                        tenant.as_deref(),
                    ),
                    cli::RelayRootAction::Rm { target, dir } => {
                        relay::manage_roots(&home, dir.as_deref(), "rm", Some(&target), None)
                    }
                };
                match res {
                    Ok(text) => {
                        out::line(&text);
                        0
                    }
                    Err(e) => {
                        eprintln!("pi-famulus: {e}");
                        1
                    }
                }
            }
            cli::RelayAction::Info { dir, json } => {
                match relay::info_relay(&home, dir.as_deref(), json) {
                    Ok(text) => {
                        out::line(&text);
                        0
                    }
                    Err(e) => {
                        eprintln!("pi-famulus: {e}");
                        1
                    }
                }
            }
        },
        Sub::Intercom { options, action } => {
            run_client(intercom::cli::run(home, options, action)).await
        }
        Sub::Daemon {
            foreground,
            handover,
        } => daemon::run(home, foreground, handover).await,
        Sub::Status { json } => run_client(inspect::cmd_status(&home, json)).await,
        Sub::Config { action } => match action {
            cli::ConfigAction::Get { key } => {
                if key != "max-load" {
                    eprintln!("unknown config key: {key}");
                    1
                } else {
                    match load::max_load(&home) {
                        Ok(setting) => {
                            out::line(&setting.display());
                            0
                        }
                        Err(e) => {
                            eprintln!("pi-famulus: invalid config: {e}");
                            1
                        }
                    }
                }
            }
            cli::ConfigAction::Set { key, value } => {
                if key != "max-load" {
                    eprintln!("unknown config key: {key}");
                    1
                } else {
                    match load::MaxLoadSetting::parse(&value) {
                        Ok(setting) => match load::set_max_load(&home, setting) {
                            Ok(_previous) => {
                                if let Ok(mut conn) =
                                    client::connect_existing(&home, &client::HelloMode::Cli).await
                                {
                                    let _: Result<proto::UnitOk, String> =
                                        conn.roundtrip(proto::RequestKind::CapacityChanged).await;
                                }
                                0
                            }
                            Err(e) => {
                                eprintln!("pi-famulus: {e}");
                                1
                            }
                        },
                        Err(e) => {
                            eprintln!("{e}");
                            1
                        }
                    }
                }
            }
        },
        Sub::Sessions { json } => run_client(inspect::cmd_sessions(&home, json)).await,
        Sub::List {
            all,
            session,
            cwd,
            since,
            json,
        } => {
            let opts = inspect::LsOpts {
                all,
                session,
                cwd,
                since,
                json,
            };
            run_client(inspect::cmd_ls(&home, opts)).await
        }
        Sub::Show { id, json } => run_client(inspect::cmd_show(&home, &id, json)).await,
        Sub::Stats {
            by,
            session,
            cwd,
            since,
            json,
        } => {
            let opts = stats::StatsOpts {
                by,
                session,
                cwd,
                since,
                json,
            };
            run_client(stats::cmd_stats(&home, opts)).await
        }
        Sub::Top {
            json,
            once,
            interval,
            session,
            cwd,
        } => {
            if !top::wants_interactive(json, once) {
                run_client(stats::cmd_top(
                    &home,
                    json,
                    session.as_deref(),
                    cwd.as_deref(),
                ))
                .await
            } else {
                match crate::fmt::parse_duration(&interval) {
                    Ok(ms) if ms > 0 => run_client(top::run(&home, ms, session, cwd, None)).await,
                    Ok(_) => {
                        eprintln!("pi-famulus: interval must be greater than 0");
                        1
                    }
                    Err(e) => {
                        eprintln!("pi-famulus: {e}");
                        1
                    }
                }
            }
        }
        Sub::Agent { id, full, follow } => {
            run_client(inspect::cmd_agent(&home, &id, full, follow)).await
        }
        Sub::Events {
            follow,
            session,
            id,
            since,
            json,
        } => {
            let opts = inspect::EventsOpts {
                follow,
                session,
                id,
                since,
                json,
            };
            run_client(inspect::cmd_events(&home, opts)).await
        }
        Sub::Output {
            task_id,
            follow,
            max_bytes,
        } => run_client(client::cmd_output(&home, &task_id, follow, max_bytes)).await,
        Sub::Stop { task_id } => run_client(client::cmd_stop(&home, &task_id)).await,
        Sub::KillSession { session_id } => {
            run_client(client::cmd_kill_session(&home, &session_id)).await
        }
        Sub::Attach { target } => {
            if !crate::sys::stdio_interactive() {
                eprintln!("pi-famulus attach needs a terminal");
                1
            } else {
                run_client(top::run(&home, 1_000, None, None, Some(target))).await
            }
        }
        Sub::Doctor => client::cmd_doctor(&home).await,
        Sub::Shutdown => run_client(client::cmd_shutdown(&home)).await,
        Sub::Serve => run_client(client::cmd_serve(&home)).await,
        Sub::Upgrade => run_client(client::cmd_upgrade(&home)).await,
        Sub::Log {
            task_id,
            follow,
            lines,
            stderr,
        } => {
            run_client(client::cmd_log(
                &home,
                follow,
                lines,
                task_id.as_deref(),
                stderr,
            ))
            .await
        }
        Sub::Tail {
            task_id,
            follow,
            lines,
            stderr,
        } => {
            let _ = follow; // Accepted for `tail -f`; tail always follows.
            run_client(client::cmd_log(
                &home,
                true,
                lines,
                Some(task_id.as_str()),
                stderr,
            ))
            .await
        }
        Sub::Start {
            session,
            kind,
            cwd,
            timeout_ms,
            background,
            command,
        } => {
            run_client(client::cmd_start(
                &home, &session, &kind, cwd, timeout_ms, background, &command,
            ))
            .await
        }
        Sub::Wait { task_id, budget_ms } => {
            run_client(client::cmd_wait(&home, &task_id, budget_ms)).await
        }
        Sub::Completion { shell } => {
            let shell = match shell.as_str() {
                "bash" => usage::complete::Shell::Bash,
                "zsh" => usage::complete::Shell::Zsh,
                "fish" => usage::complete::Shell::Fish,
                _ => unreachable!("shell is constrained by the CLI definition"),
            };
            out::bytes(Cli::completion_script(shell).as_bytes());
            0
        }
    };
    if let Some(p) = pager {
        p.finish();
    }
    std::process::exit(code);
}

async fn run_client(f: impl std::future::Future<Output = Result<(), String>>) -> i32 {
    match f.await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("pi-famulus: {e}");
            1
        }
    }
}
