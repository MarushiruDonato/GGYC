//! 使用临时的双向配对身份。在 127.0.0.1 上测试真正的 Mac 主机与客户端。
//! 默认只发送合成画面。真实桌面测试不显示、不写盘、不注入输入。
#![cfg(target_os = "macos")]

use anyhow::{Context, Result, ensure};
use peerlink::Store;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader, Lines},
    process::{ChildStdout, Command},
    time::timeout,
};

struct TestDir(PathBuf);
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn app(home: &Path, dir: &Path) -> Command {
    let bin =
        std::env::var_os("GGYC_TEST_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_ggyc").into());
    let mut c = Command::new(bin);
    if std::env::var_os("GGYC_TEST_BIN").is_some() {
        c.env_clear().env("PATH", "/usr/bin:/bin");
    }
    c.env("HOME", home).env("GGYC_HOME", dir).kill_on_drop(true);
    c
}

async fn event(lines: &mut Lines<BufReader<ChildStdout>>, expected: &str) -> Result<Value> {
    let line = timeout(Duration::from_secs(15), lines.next_line())
        .await??
        .context("host exited")?;
    let msg: Value = serde_json::from_str(&line)?;
    ensure!(msg["event"] == expected, "expected {expected}, got {msg}");
    Ok(msg)
}

/// 同一条已验证的 QUIC 连接内，修改码率、分辨率、编码格式，暂停后重新开流。
async fn switch_profiles(addr: &str, client: &Store) -> Result<()> {
    use stream_proto::{
        Capabilities, Codec, ControlMessage as Msg, Quality, VideoProfile,
        control::PROTOCOL_VERSION, datagram::Datagram, read_control, write_control,
    };
    let (_ep, conn) = stream_proto::connect_lan(addr.parse()?).await?;
    let host = peerlink::lan_auth::prove(&conn, &client.secret_key()?, "switch").await?;
    ensure!(host.paired(client)?.is_some());
    let (mut tx, mut rx) = conn.open_bi().await?;
    write_control(
        &mut tx,
        &Msg::Hello {
            protocol_version: PROTOCOL_VERSION,
            role: "client".into(),
            capabilities: Capabilities {
                codecs: vec![Codec::H264, Codec::Hevc],
                ..Default::default()
            },
            chain: vec![],
            allow_loop: false,
        },
    )
    .await?;
    let Msg::HostState { capabilities, .. } = read_control(&mut rx).await? else {
        anyhow::bail!("missing host capabilities")
    };
    ensure!(capabilities.encoders.iter().any(|e| e.id == "videotoolbox"));
    let basic = VideoProfile {
        height: 720,
        ..Default::default()
    };
    for (seq, profile) in [
        basic,
        VideoProfile {
            quality: Quality::High,
            ..basic
        },
        VideoProfile::default(),
        VideoProfile {
            codec: Codec::Hevc,
            fps: 30,
            ..basic
        },
        basic,
    ]
    .into_iter()
    .enumerate()
    {
        if seq == 4 {
            write_control(&mut tx, &Msg::StopStream).await?;
        }
        write_control(&mut tx, &Msg::Heartbeat { seq: seq as u64 }).await?;
        let cmd = if seq == 0 || seq == 4 {
            Msg::StartStream {
                profile,
                monitor_index: -1,
            }
        } else {
            Msg::SetProfile { profile }
        };
        write_control(&mut tx, &cmd).await?;
        let mut key = false;
        // read_control 不能被 select! 取消。独立读取数据报直到这一档的首个关键帧。
        let recv = async {
            while !key {
                if let Datagram::VideoShard(f) =
                    Datagram::decode_bytes(conn.read_datagram().await?)?
                {
                    key = f.is_keyframe && f.codec == profile.codec && f.shard_idx == 0;
                }
            }
            anyhow::Ok(())
        };
        let stats = async {
            loop {
                if let Msg::HostStats {
                    profile: p,
                    encoder,
                    ..
                } = read_control(&mut rx).await?
                    && p == profile
                    && encoder.as_deref() == Some("videotoolbox")
                {
                    break;
                }
            }
            anyhow::Ok(())
        };
        tokio::try_join!(recv, stats)?;
    }
    conn.close(0u32.into(), b"done");
    Ok(())
}

async fn end_to_end(desktop: bool) -> Result<()> {
    let source = if desktop { "desktop" } else { "test" };
    let dir = std::env::temp_dir().join(format!("ggyc-host-{source}-{}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let dir = TestDir(dir);
    let host = Store::at(dir.0.join("host"))?;
    let client = Store::at(dir.0.join("client"))?;
    host.add_device("Client", client.secret_key()?.public())?;
    client.add_device("Host", host.secret_key()?.public())?;

    let mut server = app(&dir.0, host.dir())
        .args([
            "host",
            "--bind",
            "127.0.0.1:0",
            "--source",
            source,
            "--no-p2p",
            "--json",
        ])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
    let ready = event(&mut lines, "ready").await?;
    let addr = ready["listen"].as_str().context("listen address")?;
    ensure!(addr.starts_with("127.0.0.1:"));
    if desktop {
        ensure!(ready["monitors"][0]["is_primary"] == true);
    }

    let stranger = Store::at(dir.0.join("stranger"))?;
    let (ep, conn) = stream_proto::connect_lan(addr.parse()?).await?;
    let refused = timeout(
        Duration::from_secs(8),
        peerlink::lan_auth::prove(&conn, &stranger.secret_key()?, "stranger"),
    )
    .await?;
    ensure!(refused.is_err(), "unpaired connection accepted");
    conn.close(0u32.into(), b"done");
    drop(ep);

    if !desktop {
        timeout(Duration::from_secs(14), switch_profiles(addr, &client)).await??;
        event(&mut lines, "connected").await?;
        let ended = event(&mut lines, "session_end").await?;
        ensure!(
            ended["ok"] == true && ended["summary"]["rebuild_count"].as_u64().unwrap_or(0) >= 2,
            "{ended}"
        );
        ensure!(ended["summary"]["heartbeat_pauses"] == 0, "{ended}");
    }
    for (codec, height) in [
        ("h264", "720"),
        ("hevc", "2160"),
        ("h264", "2160"),
        ("h264", "1080"),
    ] {
        let frames = if desktop { 12 } else { 90 };
        let mut c = app(&dir.0, client.dir());
        c.args([
            "connect",
            addr,
            "--codec",
            codec,
            "--height",
            height,
            "--view-only",
            "--no-audio",
            "--frames",
            &frames.to_string(),
            "--json",
        ]);
        if desktop {
            c.arg("--no-display");
        }
        let output = timeout(Duration::from_secs(25), c.output()).await??;
        ensure!(
            output.status.success(),
            "client failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stats: Value = serde_json::from_slice(&output.stdout)?;
        event(&mut lines, "connected").await?;
        let ended = event(&mut lines, "session_end").await?;
        ensure!(ended["ok"] == true, "{ended}");
        ensure!(ended["summary"]["input_events"] == 0);
        ensure!(
            stats["frames_delivered"].as_u64().unwrap_or_default() >= frames,
            "{stats}"
        );
        if !desktop {
            ensure!(
                stats["frames_decoded"].as_u64().unwrap_or_default() >= frames,
                "{stats}"
            );
            ensure!(
                stats["decode_to_present_ms_median"].is_number(),
                "no Metal presentation: {stats}"
            );
        }
        println!(
            "{source} {height}p {codec} delivered={} decoded={} present_ms={} loss={}",
            stats["frames_delivered"],
            stats["frames_decoded"],
            stats["decode_to_present_ms_median"],
            stats["final_loss_pct"]
        );
    }
    let id = server.id().context("host pid")?;
    ensure!(
        Command::new("/bin/kill")
            .args(["-INT", &id.to_string()])
            .status()
            .await?
            .success()
    );
    ensure!(
        timeout(Duration::from_secs(8), server.wait())
            .await??
            .success()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires VideoToolbox and a visible Mac desktop"]
async fn paired_host_decode_and_reconnect() -> Result<()> {
    end_to_end(false).await
}

#[tokio::test]
#[ignore = "requires screen recording permission, local receive only"]
async fn paired_host_desktop_receive_only() -> Result<()> {
    end_to_end(true).await
}
