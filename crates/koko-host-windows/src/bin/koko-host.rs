#[cfg(windows)]
#[path = "koko_host/audio.rs"]
mod audio;
#[cfg(any(windows, test))]
#[path = "koko_host/desktop_worker.rs"]
mod desktop_worker;
#[cfg(windows)]
#[path = "koko_host/gui_bridge.rs"]
mod gui_bridge;
#[cfg(windows)]
#[path = "koko_host/media.rs"]
mod media;
#[cfg(windows)]
#[path = "koko_host/power.rs"]
mod power;
#[cfg(any(windows, test))]
#[path = "koko_host/session_lock.rs"]
mod session_lock;
#[cfg(windows)]
#[path = "koko_host/video.rs"]
mod video;

/// Behaviour the app can turn off or on with flags after the device name.
#[cfg(any(windows, test))]
#[derive(Debug, PartialEq)]
struct HostOptions {
    cross_system_shortcuts: bool,
    lock_after_session: bool,
    keep_awake: bool,
    keep_awake_on_battery: bool,
}

#[cfg(any(windows, test))]
impl HostOptions {
    const DEFAULT: Self = Self {
        cross_system_shortcuts: true,
        lock_after_session: true,
        keep_awake: true,
        keep_awake_on_battery: false,
    };

    fn parse(flags: &[String]) -> Option<Self> {
        let mut options = Self::DEFAULT;
        for flag in flags {
            match flag.as_str() {
                "--no-cross-system-shortcuts" => options.cross_system_shortcuts = false,
                "--no-lock-after-session" => options.lock_after_session = false,
                "--no-keep-awake" => options.keep_awake = false,
                "--keep-awake-on-battery" => options.keep_awake_on_battery = true,
                _ => return None,
            }
        }
        Some(options)
    }
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("koko-host requires an interactive Windows desktop");
    std::process::ExitCode::FAILURE
}

#[cfg(any(windows, test))]
fn pair_decision(line: &str, pending: Option<u64>) -> Option<bool> {
    let mut fields = line.split_whitespace();
    let (Some(action), Some(id), None) = (fields.next(), fields.next(), fields.next()) else {
        return None;
    };
    if Some(id.parse::<u64>().ok()?) != pending {
        return None;
    }
    match action {
        "approve" => Some(true),
        "decline" => Some(false),
        _ => None,
    }
}

#[cfg(windows)]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    console::run().await
}

#[cfg(windows)]
mod console {
    use super::{
        HostOptions, audio,
        desktop_worker::{Action, DesktopWorker, next_action},
        gui_bridge, pair_decision,
        power::Away,
        video,
    };
    use koko_host_windows::{
        Command, DesktopBackend, Event, Host, Origin, WindowsDesktopBackend, WindowsDesktopInput,
    };
    use koko_proto::{DEFAULT_PORT, RemoteCommand, RemoteKey, RemoteReply};
    use std::{env, fs, io, net::SocketAddr, path::PathBuf, thread, time::Duration};
    use tokio::sync::mpsc;
    use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;

    #[derive(Clone, Copy)]
    enum ClipboardOperation {
        Read,
        Target,
        Publish,
    }

    impl ClipboardOperation {
        fn accepts(self, reply: &RemoteReply) -> bool {
            matches!(
                (self, reply),
                (_, RemoteReply::Error { .. })
                    | (Self::Read, RemoteReply::ClipboardItems { .. })
                    | (Self::Target, RemoteReply::ClipboardFolder { .. })
                    | (Self::Publish, RemoteReply::Ok)
            )
        }
    }

    pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
        let args: Vec<_> = env::args().skip(1).collect();
        let (gui, args) = if args.first().is_some_and(|arg| arg == "--app-bridge") {
            (true, &args[1..])
        } else {
            (false, args.as_slice())
        };
        const USAGE: &str = "usage: koko-host [<key-file> <bind-ip:port> <device-name> [--no-cross-system-shortcuts] [--no-lock-after-session] [--no-keep-awake] [--keep-awake-on-battery]]\n       koko-host --help | --version";
        let (key, bind, name, options) = match args {
            [] => {
                let directory = koko_p2p::data_directory()?;
                fs::create_dir_all(&directory)?;
                let name = env::var("COMPUTERNAME").unwrap_or_else(|_| "KoKo Windows".to_owned());
                (
                    directory.join("host.key"),
                    SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT)),
                    name,
                    HostOptions::DEFAULT,
                )
            }
            [flag] if flag == "--help" => {
                println!("{USAGE}");
                println!(
                    "Without arguments, shares this computer on UDP port {DEFAULT_PORT} using %USERPROFILE%\\.koko\\host.key. Press Ctrl+C to stop sharing."
                );
                return Ok(());
            }
            [flag] if flag == "--version" => {
                println!("koko-host {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            [flag] if flag == "--keyboard-map" => {
                println!("{}", gui_bridge::keyboard_map());
                return Ok(());
            }
            [key, bind, name, flags @ ..] => (
                PathBuf::from(key),
                bind.parse()?,
                name.clone(),
                HostOptions::parse(flags).ok_or(USAGE)?,
            ),
            _ => return Err(USAGE.into()),
        };
        koko_capture::windows::enable_per_monitor_dpi()?;
        let device_name = name.clone();
        let mut input = WindowsDesktopInput::new(options.cross_system_shortcuts);
        let mut away = Away::new(
            options.lock_after_session,
            options.keep_awake,
            options.keep_awake_on_battery,
        )?;
        let mut desktop = DesktopWorker::new(move || {
            let mut backend =
                WindowsDesktopBackend::new(device_name, gui).map_err(io::Error::other)?;
            Ok(move |request: &koko_host_windows::DesktopRequest| backend.handle(request))
        })?;
        let daemon = env::current_exe()?.with_file_name("koko-daemon.exe");
        let (sender, mut lines) = mpsc::channel(1);
        // A detached OS thread lets Ctrl+C stop the host even while stdin is idle.
        thread::Builder::new()
            .name("koko-console-input".into())
            .spawn(move || {
                for line in io::stdin().lines() {
                    if sender.blocking_send(line).is_err() {
                        break;
                    }
                }
            })?;
        let mut host = Host::spawn(&daemon, &key, bind, &name)
            .map_err(|error| format!("Could not start {}: {error}", daemon.display()))?;
        let result = if gui {
            serve(
                &mut host,
                &mut desktop,
                &mut input,
                &mut away,
                &mut lines,
                true,
            )
            .await
        } else {
            println!("Starting KoKo host {name:?} (PID {})", std::process::id());
            println!("Press Ctrl+C to stop sharing");
            tokio::select! {
                result = tokio::signal::ctrl_c() => result,
                result = serve(&mut host, &mut desktop, &mut input, &mut away, &mut lines, false) => result,
            }
        };
        input.release();
        drop(desktop);
        let status = host.shutdown(Duration::from_secs(3)).await;
        result?;
        let status = status?;
        if !status.success() {
            return Err(format!("koko-daemon exited with {status}").into());
        }
        Ok(())
    }

    async fn serve(
        host: &mut Host,
        desktop: &mut DesktopWorker,
        input: &mut WindowsDesktopInput,
        away: &mut Away,
        lines: &mut mpsc::Receiver<io::Result<String>>,
        gui: bool,
    ) -> io::Result<()> {
        let mut pending = None;
        let mut clipboard = None;
        // The daemon expires this class of requests at nine seconds. Leave time
        // to serialize and deliver the reply over the local pipe.
        const DESKTOP_LIMIT: Duration = Duration::from_secs(7);
        loop {
            match next_action(host.next_event(), lines, desktop).await {
                Action::Event(event) => {
                    let event = event?;
                    if let Some(event) = &event {
                        away.observe(event);
                        if gui {
                            gui_bridge::report(event);
                        }
                    }
                    match event {
                        Some(Event::Listening(address)) if !gui => {
                            println!("Listening on {address}")
                        }
                        Some(Event::DeviceId(id)) if !gui => println!("Device ID: {id}"),
                        Some(Event::PairCode(code)) if !gui => {
                            println!("Pair code: {}", code.expose())
                        }
                        Some(Event::PairInvite(invite)) if !gui => {
                            println!("Pair invite: {}", invite.expose())
                        }
                        Some(Event::PairRequest { id, peer, details }) => {
                            pending = Some(id);
                            // Quoted debug rendering keeps an untrusted peer name on one line.
                            if !gui {
                                println!(
                                    "Pair request {id}: {:?} from {peer}, {:?}, scope {}",
                                    details.name,
                                    details.kind,
                                    details.scope.as_str()
                                );
                                println!("Enter approve {id} or decline {id}");
                            }
                        }
                        Some(Event::PairApproved | Event::AgentSession { .. }) => {
                            pending = None;
                            if !gui {
                                println!("Pair approved");
                            }
                        }
                        Some(Event::PairDeclined | Event::PairRequestEnded) => {
                            pending = None;
                            if !gui {
                                println!("Pair request closed");
                            }
                        }
                        Some(Event::PairCodeLocked) if !gui => println!("Pair code locked"),
                        Some(Event::PointerClosed) => input.release(),
                        Some(Event::SessionClosed) => {
                            clipboard = None;
                            input.release();
                        }
                        Some(Event::Desktop(request)) => {
                            let id = request.id;
                            let reply = match request.command {
                                RemoteCommand::ClipboardRead { .. }
                                | RemoteCommand::ClipboardTarget { .. }
                                | RemoteCommand::ClipboardPublish { .. }
                                    if gui && matches!(request.origin, Origin::Person) =>
                                {
                                    if clipboard.is_some() {
                                        RemoteReply::error("clipboard_busy")
                                    } else {
                                        let (operation, sequence, ready) = match request.command {
                                            RemoteCommand::ClipboardRead { .. } => {
                                                let sequence =
                                                    unsafe { GetClipboardSequenceNumber() };
                                                (
                                                    ClipboardOperation::Read,
                                                    Some(sequence),
                                                    input.clipboard_key(RemoteKey::Copy),
                                                )
                                            }
                                            RemoteCommand::ClipboardTarget { .. } => {
                                                (ClipboardOperation::Target, None, RemoteReply::Ok)
                                            }
                                            _ => (
                                                ClipboardOperation::Publish,
                                                None,
                                                input.check_clipboard_input(),
                                            ),
                                        };
                                        if matches!(ready, RemoteReply::Ok) {
                                            clipboard = Some((id, operation));
                                            gui_bridge::clipboard_request(&request, sequence);
                                            continue;
                                        }
                                        ready
                                    }
                                }
                                RemoteCommand::Video {
                                    display,
                                    edge,
                                    quality,
                                    fps,
                                    hevc,
                                    feedback,
                                    cursor,
                                    ..
                                } => {
                                    let options = koko_capture::windows::VideoOptions {
                                        display,
                                        edge,
                                        quality,
                                        fps,
                                        hevc,
                                        cursor: cursor.unwrap_or(false),
                                    };
                                    match video::start(
                                        request.video_socket.as_deref().unwrap_or_default(),
                                        options,
                                        feedback,
                                    ) {
                                        Ok(()) => RemoteReply::Ok,
                                        Err(error) => {
                                            eprintln!("Cannot start Windows video: {error}");
                                            RemoteReply::error("video_capture_failed")
                                        }
                                    }
                                }
                                RemoteCommand::Audio {
                                    timestamps,
                                    feedback,
                                    ..
                                } => match audio::start(
                                    request.video_socket.as_deref().unwrap_or_default(),
                                    timestamps,
                                    feedback,
                                ) {
                                    Ok(()) => RemoteReply::Ok,
                                    Err(error) => {
                                        eprintln!("Cannot start Windows audio: {error}");
                                        RemoteReply::error("audio_capture_failed")
                                    }
                                },
                                RemoteCommand::AudioVolume { level } => audio::volume(level),
                                RemoteCommand::Displays
                                | RemoteCommand::Screenshot
                                | RemoteCommand::Capture { .. }
                                | RemoteCommand::Wallpaper => {
                                    match desktop.submit(request, DESKTOP_LIMIT) {
                                        Ok(()) => continue,
                                        Err((_, reply)) => reply,
                                    }
                                }
                                RemoteCommand::Pointer { .. }
                                | RemoteCommand::Click { .. }
                                | RemoteCommand::Key { .. }
                                | RemoteCommand::Text { .. } => input.handle(&request),
                                _ => RemoteReply::error("desktop_unavailable"),
                            };
                            host.send(Command::DesktopReply(id, &reply)).await?;
                        }
                        Some(_) => {}
                        None => return Ok(()),
                    }
                }
                Action::DesktopReply(Some((id, reply))) => {
                    host.send(Command::DesktopReply(id, &reply)).await?;
                }
                Action::DesktopReply(None) => {}
                Action::Input(line) => {
                    let Some(line) = line else { return Ok(()) };
                    let line = line?;
                    if gui {
                        if let Ok(action) = serde_json::from_str::<gui_bridge::Action>(&line) {
                            if let gui_bridge::Action::ClipboardReply { id, mut reply } = action {
                                if let Some((current, operation)) =
                                    clipboard.filter(|(current, _)| *current == id)
                                {
                                    clipboard = None;
                                    if !operation.accepts(&reply) {
                                        reply = RemoteReply::error("clipboard_failed");
                                    } else if matches!(
                                        (operation, &reply),
                                        (ClipboardOperation::Publish, RemoteReply::Ok)
                                    ) {
                                        reply = input.clipboard_key(RemoteKey::Paste);
                                    }
                                    host.send(Command::DesktopReply(current, &reply)).await?;
                                }
                            } else if let Some(command) = action.command(&mut pending) {
                                if matches!(
                                    action,
                                    gui_bridge::Action::EndSession
                                        | gui_bridge::Action::ForgetTrusted
                                ) {
                                    away.end_here();
                                }
                                host.send(command).await?;
                            }
                        }
                        continue;
                    }
                    match pair_decision(&line, pending) {
                        Some(approved) => {
                            let id = pending.take().expect("validated pending request");
                            let command = if approved {
                                Command::Approve(id, None)
                            } else {
                                Command::Decline(id)
                            };
                            host.send(command).await?;
                        }
                        None => println!(
                            "Use approve <request-id> or decline <request-id> for the current request"
                        ),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_host_options_after_the_device_name() {
        let flags = |list: &[&str]| list.iter().map(|flag| flag.to_string()).collect::<Vec<_>>();
        assert_eq!(HostOptions::parse(&[]), Some(HostOptions::DEFAULT));
        assert_eq!(
            HostOptions::parse(&flags(&[
                "--no-lock-after-session",
                "--keep-awake-on-battery"
            ])),
            Some(HostOptions {
                lock_after_session: false,
                keep_awake_on_battery: true,
                ..HostOptions::DEFAULT
            })
        );
        assert_eq!(HostOptions::parse(&flags(&["--lock"])), None);
    }

    #[test]
    fn ties_console_approval_to_the_shown_request() {
        assert_eq!(pair_decision("approve 12", Some(12)), Some(true));
        assert_eq!(pair_decision("decline 12", Some(12)), Some(false));
        assert_eq!(pair_decision("approve 12", Some(13)), None);
        assert_eq!(pair_decision("approve 12", None), None);
        assert_eq!(pair_decision("approve", Some(12)), None);
        assert_eq!(pair_decision("approve 12 extra", Some(12)), None);
    }
}
