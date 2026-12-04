use super::{DAEMON, LIMIT, SyntheticDesktop, event, pair};
use iroh::{EndpointAddr, SecretKey, endpoint::RecvStream};
use koko_host_windows::{Command, DesktopRequest, Event, Host, Origin};
use koko_p2p::{load_identity, remote::RemoteClient};
use koko_proto::{FEEDBACK_ACK, FEEDBACK_KEY_FRAME, ImageFormat, RemoteCommand, RemoteReply};
use std::{error::Error, io, path::Path, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

async fn desktop_request(host: &mut Host) -> io::Result<DesktopRequest> {
    loop {
        if let Event::Desktop(request) = event(host).await? {
            return Ok(request);
        }
    }
}

async fn connect_video(host: &mut Host) -> io::Result<impl AsyncRead + AsyncWrite + Unpin + use<>> {
    let request = desktop_request(host).await?;
    assert!(matches!(
        request.command,
        RemoteCommand::Video { feedback: true, .. }
    ));
    assert_eq!(request.origin, Origin::Person);
    let name = request
        .video_socket
        .expect("daemon supplies the video endpoint");

    #[cfg(windows)]
    let pipe = {
        assert!(name.starts_with(r"\\.\pipe\koko-video-"));
        tokio::net::windows::named_pipe::ClientOptions::new().open(name)?
    };
    #[cfg(unix)]
    let pipe = tokio::net::UnixStream::connect(name).await?;

    host.send(Command::DesktopReply(request.id, &RemoteReply::Ok))
        .await?;
    Ok(pipe)
}

async fn check_probe(
    pipe: &mut (impl AsyncWrite + Unpin),
    frames: &mut RecvStream,
    probe: &[u8],
) -> Result<(), Box<dyn Error>> {
    pipe.write_all(probe).await?;
    let mut received = vec![0; probe.len()];
    frames.read_exact(&mut received).await?;
    assert_eq!(received, probe);
    Ok(())
}

async fn exercise_video(
    host: &mut Host,
    controller: SecretKey,
    endpoint: EndpointAddr,
) -> Result<(), Box<dyn Error>> {
    let client = RemoteClient::connect(controller.clone(), endpoint.clone()).await?;
    let video = RemoteCommand::Video {
        display: 7,
        edge: 1280,
        quality: 70,
        fps: 30,
        audio: false,
        hevc: false,
        chroma444: false,
        feedback: true,
    };
    let (mut feedback, mut frames) = client.open_stream(&video).await?;
    let mut pipe = connect_video(host).await?;
    // These are protocol feedback messages and opaque transport bytes, respectively.
    // No capture output or macOS video format is asserted here.
    const CONTROLS: [u8; 14] = [
        0,
        0,
        0,
        5,
        FEEDBACK_ACK,
        0,
        0,
        0,
        42,
        0,
        0,
        0,
        1,
        FEEDBACK_KEY_FRAME,
    ];
    feedback.write_all(&CONTROLS).await?;
    feedback.finish()?;
    let mut received = [0; CONTROLS.len()];
    pipe.read_exact(&mut received).await?;
    assert_eq!(received, CONTROLS);
    check_probe(&mut pipe, &mut frames, b"first video stream").await?;

    let capture = RemoteCommand::Capture {
        display: 7,
        edge: 320,
        quality: 75,
        format: Some(ImageFormat::Png),
        cursor: Some(true),
    };
    let text = RemoteCommand::Text {
        text: "probe".into(),
    };
    tokio::try_join!(
        async {
            assert!(matches!(
                client.send(&capture).await?,
                RemoteReply::Image { .. }
            ));
            assert!(matches!(client.send(&text).await?, RemoteReply::Ok));
            Ok::<_, Box<dyn Error>>(())
        },
        async {
            let request = desktop_request(host).await?;
            host.dispatch(&mut SyntheticDesktop::default(), &request)
                .await?;
            let request = desktop_request(host).await?;
            assert!(matches!(request.command, RemoteCommand::Text { text } if text == "probe"));
            host.send(Command::DesktopReply(request.id, &RemoteReply::Ok))
                .await?;
            Ok::<_, Box<dyn Error>>(())
        },
    )?;
    check_probe(&mut pipe, &mut frames, b"after still capture and text").await?;

    frames.stop(0u32.into())?;
    assert_eq!(
        pipe.read(&mut [0]).await?,
        0,
        "controller stop closes the video pipe"
    );

    let mut replacement = client.open_command(&video).await?;
    let mut pipe = connect_video(host).await?;
    check_probe(&mut pipe, &mut replacement, b"reopened video stream").await?;
    client.close().await;
    assert_eq!(
        pipe.read(&mut [0]).await?,
        0,
        "disconnect closes the video pipe"
    );

    let client = RemoteClient::connect(controller, endpoint).await?;
    let mut reconnected = client.open_command(&video).await?;
    let mut pipe = connect_video(host).await?;
    check_probe(&mut pipe, &mut reconnected, b"video stream after reconnect").await?;
    drop(pipe);
    assert!(reconnected.read_to_end(1).await?.is_empty());
    client.close().await;
    Ok(())
}

#[tokio::test]
async fn real_desktop_bridge_serves_and_reopens_a_video_pipe() -> Result<(), Box<dyn Error>> {
    let daemon = Path::new(DAEMON);
    let agent = daemon.with_file_name(format!("koko-agent{}", std::env::consts::EXE_SUFFIX));
    assert!(agent.is_file(), "select both koko-daemon and koko-agent");
    let dir = tempfile::tempdir()?;
    let key = dir.path().join("controller.key");
    let mut host = Host::spawn(
        daemon,
        &dir.path().join("host.key"),
        "127.0.0.1:0".parse()?,
        "1.3 video transport test",
    )?;
    let outcome = timeout(LIMIT, async {
        let paired = pair(&mut host, &agent, key.as_os_str()).await?;
        let id = paired["host_id"]
            .as_str()
            .ok_or("missing host id")?
            .parse()?;
        let address = paired["address"]
            .as_str()
            .ok_or("missing address")?
            .parse()?;
        let endpoint = EndpointAddr::new(id).with_ip_addr(address);
        exercise_video(&mut host, load_identity(&key)?, endpoint).await
    })
    .await;
    assert!(host.shutdown(Duration::from_secs(5)).await?.success());
    outcome?
}
