//! 在有图形会话的 Mac 上用本机 FFmpeg 生成测试画面。只监听回环，不采集桌面、不注入输入。
//! 设置 GGYC_TEST_BIN 可以直接测试解压后的应用。
#![cfg(target_os = "macos")]

use anyhow::{Context, Result, ensure};
use std::{process::Stdio, time::Duration};
use stream_proto::{
    Capabilities, Codec, ControlMessage, LanServer, MonitorInfo, VideoProfile, packetize_frame,
    read_control, write_control,
};
use tokio::{process::Command, time::timeout};

async fn stream(
    host: LanServer,
    store: peerlink::Store,
    codec: Codec,
    frame: Vec<u8>,
) -> Result<()> {
    let conn = host.accept().await.context("没有客户端")?.await?;
    peerlink::lan_auth::identify(&conn, &store, "Mac loopback")
        .await?
        .finish(true, "")
        .await?;
    let (mut tx, mut rx) = conn.accept_bi().await?;
    ensure!(matches!(
        read_control(&mut rx).await?,
        ControlMessage::Hello { .. }
    ));
    write_control(
        &mut tx,
        &ControlMessage::HostState {
            monitors: vec![MonitorInfo {
                index: 0,
                name: "Test".into(),
                width: 640,
                height: 360,
                is_primary: true,
            }],
            active_monitor: 0,
            active_profile: VideoProfile {
                codec,
                ..Default::default()
            },
            capabilities: Capabilities {
                codecs: vec![codec],
                ..Default::default()
            },
        },
    )
    .await?;
    loop {
        if let ControlMessage::StartStream { profile, .. } = read_control(&mut rx).await? {
            ensure!(profile.codec == codec);
            break;
        }
    }
    let mut seq = 1;
    for id in 1..=250 {
        if conn.close_reason().is_some() {
            break;
        }
        let (packets, fec) = packetize_frame(
            id,
            u64::from(id) * 33_333,
            codec,
            true,
            &frame,
            1000,
            &mut seq,
        )?;
        for packet in packets {
            if conn.send_datagram(packet.encode()?).is_err() {
                return Ok(());
            }
        }
        for parity in fec {
            if conn.send_datagram(parity.encode()).is_err() {
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(33)).await;
    }
    Ok(())
}

async fn check(codec: Codec, encoder: &str, format: &str) -> Result<()> {
    let ffmpeg = Command::new("ffmpeg")
        .args([
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=30",
            "-frames:v",
            "1",
            "-c:v",
            encoder,
            "-pix_fmt",
            "yuv420p",
            "-f",
            format,
            "-",
        ])
        .output()
        .await?;
    ensure!(
        ffmpeg.status.success(),
        "{}",
        String::from_utf8_lossy(&ffmpeg.stderr)
    );
    let dir = std::env::temp_dir().join(format!("ggyc-mac-{}-{format}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let store = peerlink::Store::at(dir.join("host"))?;
    let host = LanServer::bind("127.0.0.1:0".parse()?)?;
    let addr = host.local_addr().to_string();
    let binary =
        std::env::var_os("GGYC_TEST_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_ggyc").into());
    let mut cmd = Command::new(binary);
    if std::env::var_os("GGYC_TEST_BIN").is_some() {
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &dir);
    }
    let child = cmd
        .env("GGYC_HOME", dir.join("client"))
        .args([
            "connect",
            &addr,
            "--view-only",
            "--no-audio",
            "--frames",
            "15",
            "--json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let result = timeout(Duration::from_secs(20), async {
        tokio::join!(
            stream(host, store, codec, ffmpeg.stdout),
            child.wait_with_output()
        )
    })
    .await;
    std::fs::remove_dir_all(dir)?;
    let (server, output) = result?;
    let output = output?;
    ensure!(
        output.status.success(),
        "{:?}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    server?;
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    println!("{format}: {report}");
    ensure!(report["frames_decoded"].as_u64().unwrap_or(0) >= 15);
    ensure!(
        report["decode_to_present_ms_median"].is_number(),
        "Metal 未返回上屏时间"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "需要 FFmpeg、VideoToolbox 和可见的 Mac 桌面"]
async fn presents_h264_and_hevc() -> Result<()> {
    check(Codec::H264, "libx264", "h264").await?;
    check(Codec::Hevc, "libx265", "hevc").await
}
