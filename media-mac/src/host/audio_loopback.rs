//! scripts/tests/mac-media.sh 只提供由正弦波生成的 Opus 包。使用本机回环和合成视频，
//! 经实际音频回调、会话开关和 QUIC 数据报，按 Windows 播放端格式解码至内存。
use super::*;
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::{AppSink, AppSrc};
use std::time::Duration;
use stream_host::{HostSessionConfig, run_host_session};
use stream_proto::{
    ControlMessage as Msg, Datagram, LanServer, connect_lan, control::PROTOCOL_VERSION,
    read_control, write_control,
};
use tokio::time::{sleep, timeout};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "run via scripts/tests/mac-media.sh with synthetic Opus packets"]
async fn synthetic_opus_transport() -> Result<()> {
    gst::init()?;
    let tone = std::fs::read(std::env::var("GGYC_SYNTHETIC_OPUS")?)?;
    ensure!(tone.len() == 100 * 160);
    let gate = Arc::new(AtomicBool::new(false));
    let factory = MacPipelineFactory::default().with_system_audio(gate.clone());
    let callback = Callback {
        tx: mpsc::channel(2).0,
        need_key: AtomicBool::new(false),
        control: None,
        audio: factory.audio.clone(),
        gate: Arc::default(),
    };
    let packet = |generation, bytes: &[u8]| unsafe {
        on_audio(
            (&raw const callback).cast(),
            generation,
            if bytes.is_empty() {
                std::ptr::null()
            } else {
                bytes.as_ptr()
            },
            bytes.len(),
        )
    };
    let generation = |on| async move {
        timeout(Duration::from_secs(3), async {
            loop {
                let id = packet(0, &[]);
                if (id != 0) == on {
                    break id;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
    };
    let server = LanServer::bind("127.0.0.1:0".parse()?)?;
    let addr = server.local_addr();
    let host = tokio::spawn(async move {
        let conn = server.accept().await.context("no connection")?.await?;
        run_host_session(
            conn,
            Arc::new(factory),
            HostSessionConfig {
                source: CaptureSource::Test,
                ..Default::default()
            },
        )
        .await
    });
    let (_endpoint, conn) = connect_lan(addr).await?;
    let (mut tx, mut rx) = conn.open_bi().await?;
    write_control(
        &mut tx,
        &Msg::Hello {
            protocol_version: PROTOCOL_VERSION,
            role: "client".into(),
            capabilities: Default::default(),
            chain: vec![],
            allow_loop: false,
        },
    )
    .await?;
    ensure!(matches!(
        read_control(&mut rx).await?,
        Msg::HostState { .. }
    ));
    write_control(
        &mut tx,
        &Msg::StartStream {
            profile: VideoProfile {
                height: 720,
                ..Default::default()
            },
            monitor_index: -1,
        },
    )
    .await?;
    write_control(&mut tx, &Msg::SetAudio { enabled: true }).await?;
    sleep(Duration::from_millis(150)).await;
    ensure!(
        packet(0, &[]) == 0,
        "the remote request cannot open the local gate"
    );
    gate.store(true, Ordering::Release);
    let mut id = generation(true).await?;
    let pipeline = gst::parse::launch(
        "appsrc name=src is-live=true format=time do-timestamp=false \
         caps=\"audio/x-opus,rate=48000,channels=2,channel-mapping-family=0\" ! \
         opusdec plc=true ! audioconvert ! audioresample ! audio/x-raw,format=S16LE,channels=2,rate=48000 ! \
         appsink name=out sync=false async=false"
    )?.downcast::<gst::Pipeline>().unwrap();
    let src = pipeline
        .by_name("src")
        .unwrap()
        .downcast::<AppSrc>()
        .unwrap();
    let sink = pipeline
        .by_name("out")
        .unwrap()
        .downcast::<AppSink>()
        .unwrap();
    pipeline.set_state(gst::State::Playing)?;
    let transfer = async {
        let mut samples = 0;
        let mut peak = 0;
        let mut interval = tokio::time::interval(Duration::from_millis(10));
        for (index, chunk) in tone.chunks_exact(160).enumerate() {
            interval.tick().await;
            if index == 50 {
                write_control(&mut tx, &Msg::SetAudio { enabled: false }).await?;
                generation(false).await?;
                ensure!(packet(id, chunk) == 0);
                write_control(&mut tx, &Msg::SetAudio { enabled: true }).await?;
                let previous = id;
                id = generation(true).await?;
                ensure!(id != previous);
                packet(previous, b"discard stale audio");
            }
            ensure!(packet(id, chunk) == id);
            let pkt = loop {
                if let Datagram::Audio(p) = Datagram::decode(&conn.read_datagram().await?)? {
                    break p;
                }
            };
            ensure!(pkt.seq == index as u32 && pkt.payload.as_ref() == chunk);
            ensure!(
                stream_client::audio::opus_packet_duration(chunk)
                    == Some(Duration::from_millis(10))
            );
            let mut buffer = gst::Buffer::from_slice(pkt.payload.to_vec());
            buffer
                .get_mut()
                .unwrap()
                .set_pts(gst::ClockTime::from_mseconds(index as u64 * 10));
            buffer
                .get_mut()
                .unwrap()
                .set_duration(gst::ClockTime::from_mseconds(10));
            src.push_buffer(buffer)?;
            let sample = sink
                .try_pull_sample(gst::ClockTime::SECOND)
                .context("Opus decoder stalled")?;
            let map = sample.buffer().unwrap().map_readable()?;
            samples += map.len() / 4;
            for v in map.chunks_exact(2) {
                peak = peak.max(i16::from_le_bytes([v[0], v[1]]).unsigned_abs());
            }
        }
        ensure!(
            samples == 48000 && peak > 1000,
            "PCM samples={samples} peak={peak}"
        );
        println!(
            "Opus loopback: 100 packets, {samples} stereo frames, peak={peak}, mute/resume OK"
        );
        Ok::<(), anyhow::Error>(())
    };
    let result = timeout(Duration::from_secs(8), transfer).await;
    pipeline.set_state(gst::State::Null)?;
    conn.close(0u32.into(), b"done");
    result??;
    let summary = timeout(Duration::from_secs(4), host).await???;
    ensure!(summary.audio_packets_sent == 100 && summary.frames_sent > 0);
    Ok(())
}
