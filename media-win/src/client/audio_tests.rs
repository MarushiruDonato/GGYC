//! 用真的 Opus 编解码器检查乱序和丢包后的声音是否连续。

use super::*;

const DUR: Duration = Duration::from_millis(10);
const RATE: f64 = 48_000.0;
const FREQ: f64 = 440.0;

fn pipeline(desc: &str) -> gst::Pipeline {
    gst::parse::launch(desc).unwrap().downcast().unwrap()
}

fn pull_all(p: &gst::Pipeline) -> Vec<gst::Sample> {
    let sink = p.by_name("out").unwrap().downcast::<gst_app::AppSink>().unwrap();
    let samples = std::iter::from_fn(|| sink.pull_sample().ok()).collect();
    p.set_state(gst::State::Null).unwrap();
    samples
}

fn encode(packets: u32, volume: f64) -> Vec<Vec<u8>> {
    let p = pipeline(&format!(
        "audiotestsrc freq={FREQ} volume={volume} num-buffers={packets} samplesperbuffer=480 ! \
         audio/x-raw,rate=48000,channels=2 ! opusenc bitrate=128000 frame-size=10 \
         audio-type=restricted-lowdelay bitrate-type=cbr ! appsink name=out sync=false"
    ));
    p.set_state(gst::State::Playing).unwrap();
    pull_all(&p).iter().map(|s| s.buffer().unwrap().map_readable().unwrap().to_vec()).collect()
}

/// 这 10 ms 声音的 440 Hz 幅度，和偏离正弦的部分占 `amp` 的比例：接缝处相位会突然变化，和任何一条正弦都对不上。
fn distortion(block: &[f32], amp: f64) -> (f64, f64) {
    let wave = |i: usize| (std::f64::consts::TAU * FREQ * i as f64 / RATE).sin_cos();
    let (mut ss, mut cc, mut sc, mut xs, mut xc) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (i, &x) in block.iter().enumerate() {
        let ((s, c), x) = (wave(i), f64::from(x));
        (ss, cc, sc, xs, xc) = (ss + s * s, cc + c * c, sc + s * c, xs + x * s, xc + x * c);
    }
    let det = ss * cc - sc * sc;
    let (a, b) = ((xs * cc - xc * sc) / det, (xc * ss - xs * sc) / det);
    let error: f64 = block.iter().enumerate().map(|(i, &x)| {
        let (s, c) = wave(i);
        (f64::from(x) - a * s - b * c).powi(2)
    }).sum();
    (a.hypot(b), (error / block.len() as f64).sqrt() / (amp / 2f64.sqrt()))
}

/// 解码后返回 (失真超过 10% 的片段数, 缺掉的声音毫秒数)，不看编码器起步和收尾的首尾各 100 ms。
fn decode(frames: Vec<AudioFrame>) -> (usize, f64) {
    let p = pipeline(
        "appsrc name=in format=time caps=\"audio/x-opus,rate=48000,channels=2,channel-mapping-family=0\" ! \
         opusdec plc=true ! audioconvert ! audioresample ! audio/x-raw,format=F32LE,rate=48000,channels=1 ! \
         appsink name=out sync=false",
    );
    let input = p.by_name("in").unwrap().downcast::<gst_app::AppSrc>().unwrap();
    p.set_state(gst::State::Playing).unwrap();
    let span = frames.last().unwrap().pts + DUR - frames[0].pts;
    for frame in frames {
        push_audio_frame(&input, frame).unwrap();
    }
    input.end_of_stream().unwrap();
    let mut pcm = Vec::new();
    for sample in pull_all(&p) {
        let map = sample.buffer().unwrap().map_readable().unwrap();
        pcm.extend(map.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())));
    }
    let missing = span.as_secs_f64() * 1000.0 - pcm.len() as f64 / RATE * 1000.0;
    let bad = pcm[4800..pcm.len() - 4800].chunks_exact(480).filter(|b| distortion(b, 0.5).1 > 0.1).count();
    (bad, missing)
}

/// 每 20 ms 到两个包；`late` 里的晚 6 ms，`lost` 里的没到。
fn play(packets: &[Vec<u8>], late: impl Fn(usize) -> bool, lost: impl Fn(usize) -> bool) -> Vec<AudioFrame> {
    let mut arrivals: Vec<_> = (0..packets.len())
        .filter(|&i| !lost(i))
        .map(|i| (DUR * (i - i % 2) as u32 + Duration::from_millis(if late(i) { 6 } else { 0 }), i))
        .collect();
    arrivals.sort();
    let mut jitter = AudioJitter::new(AudioLimits::WASAPI);
    jitter.set_floor(Some(Duration::from_millis(40)));
    let (mut out, mut tick) = (Vec::new(), Duration::ZERO);
    for (at, i) in arrivals {
        while tick < at {
            out.extend(jitter.poll(tick));
            tick += DUR;
        }
        out.extend(jitter.push(i as u32, &packets[i], DUR, at));
    }
    out
}

#[test]
fn reordered_and_lost_packets_leave_no_holes_in_the_sound() {
    gst::init().unwrap();
    let packets = encode(500, 0.5);
    let hit = |i: usize| i > 20 && i % 20 == 4;

    let (bad, missing) = decode(play(&packets, |_| false, |_| false));
    println!("clean: bad={bad} missing_ms={missing:.1}");
    assert_eq!(bad, 0);

    // 晚到的包直接扔掉、不补声音，就是以前的做法
    let dropped = play(&packets, |_| false, |_| false)
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !hit(*i))
        .map(|(_, f)| f)
        .collect();
    let (bad, missing) = decode(dropped);
    println!("late packets dropped: bad={bad} missing_ms={missing:.1}");
    assert!(bad >= 20 && missing > 200.0, "这个检查分辨不出断续的声音");

    let (bad, missing) = decode(play(&packets, hit, |_| false));
    println!("reordered: bad={bad} missing_ms={missing:.1}");
    assert_eq!(bad, 0);
    assert!(missing.abs() < 10.0, "{missing}");

    let frames = play(&packets, |_| false, hit);
    assert_eq!(frames.iter().filter(|f| f.payload.is_empty()).count(), 24);
    let (bad, missing) = decode(frames);
    println!("lost: bad={bad} missing_ms={missing:.1}");
    assert!(bad < 24, "{bad}");
    assert!(missing.abs() < 10.0, "{missing}");
}

/// 在真的声卡上播，再录回本进程播出的声音，数失真的 10 ms 片段。
#[test]
#[ignore = "需要播放设备，会播放约 16 秒很轻的声音"]
fn device_output_stays_clean_when_packets_are_reordered() {
    gst::init().unwrap();
    let packets = encode(800, 0.005);
    // 和 2026-12-25 那次公网连接一样，约 5% 的包晚 4～8 ms，落到后一个包后面
    let late = |i: usize| (i > 20 && i % 20 == 4).then(|| Duration::from_millis(4 + (i / 20 % 5) as u64));
    let run = |old: bool| {
        let recorder = pipeline(&format!(
            "wasapi2src loopback=true low-latency=true loopback-mode=include-process-tree loopback-target-pid={} ! \
             audioconvert ! audioresample ! audio/x-raw,format=F32LE,rate=48000,channels=1 ! \
             appsink name=out sync=false",
            std::process::id()
        ));
        crate::start_pipeline(&recorder).unwrap();
        let mut playback = AudioPlayback::new(AUDIO_OUTPUT).unwrap();
        let mut arrivals: Vec<_> = (0..packets.len())
            .filter(|&i| !old || late(i).is_none())
            .map(|i| (DUR * (i - i % 2) as u32 + late(i).unwrap_or_default(), i))
            .collect();
        arrivals.sort();
        let (start, mut tick, mut base) = (Instant::now(), DUR, None);
        let wait = |at: Duration| std::thread::sleep((start + at).saturating_duration_since(Instant::now()));
        for (at, i) in arrivals {
            while tick < at {
                wait(tick);
                playback.poll().unwrap();
                tick += DUR;
            }
            wait(at);
            if old {
                // 以前晚到的包扔掉，后面的照原来的时刻播，中间留下空当
                let now = Duration::from_nanos(playback.pipeline.current_running_time().map_or(0, |t| t.nseconds()));
                let base = *base.get_or_insert(now + Duration::from_millis(40));
                let frame = AudioFrame { payload: packets[i].clone(), pts: base + DUR * i as u32, dur: DUR, discont: i == 0 };
                push_audio_frame(&playback.appsrc, frame).unwrap();
            } else {
                playback.push(i as u32, &packets[i]).unwrap();
            }
        }
        std::thread::sleep(Duration::from_millis(200));
        let stats = playback.jitter.stats();
        drop(playback);
        recorder.send_event(gst::event::Eos::new());
        let mut pcm = Vec::new();
        for sample in pull_all(&recorder) {
            let map = sample.buffer().unwrap().map_readable().unwrap();
            pcm.extend(map.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())));
        }
        // 去掉前后没有声音的部分和起步的 1 秒
        let first = pcm.iter().position(|x| x.abs() > 1e-4).expect("没有录到声音") + 48_000;
        let last = pcm.iter().rposition(|x| x.abs() > 1e-4).unwrap() - 4_800;
        let blocks: Vec<_> = pcm[first..last].chunks_exact(480).collect();
        let mut amps: Vec<_> = blocks.iter().map(|b| distortion(b, 1.0).0).collect();
        amps.sort_by(f64::total_cmp);
        let amp = amps[amps.len() / 2];
        let bad = blocks.iter().filter(|b| {
            let (a, d) = distortion(b, amp);
            d > 0.1 || a < amp * 0.8
        }).count();
        println!("old={old} blocks={} bad={bad} {stats:?}", blocks.len());
        (blocks.len(), bad)
    };
    let (_, before) = run(true);
    let (blocks, after) = run(false);
    assert!(before > 20, "这个检查分辨不出断续的声音");
    assert!(after * 100 < blocks, "{after}/{blocks}");
}

/// 开始时没有播放设备，之后插上耳机要能听到声音。用假的输出元素代替声卡。
#[test]
fn sound_starts_once_an_output_device_appears() {
    let _serial = super::multi_session_tests::WINDOW_TESTS.blocking_lock();
    gst::init().unwrap();
    let window = WinSessionHandle::open("声音", false, true, SessionStage::Ended { reason: String::new() }, None).unwrap();
    let mut sink = window.attach_sink().unwrap();
    let packet = [0xf4, 0xff, 0xfe];
    sink.audio_output = "fakesink state-error=null-to-ready";
    sink.push_audio(0, &packet);
    assert!(sink.audio.is_none());

    sink.audio_output = "fakesink sync=true";
    // 刚失败过，隔几秒才再试
    sink.push_audio(1, &packet);
    assert!(sink.audio.is_none());
    sink.audio_retry = AudioRetry::default();
    sink.push_audio(2, &packet);
    assert!(sink.audio.is_some());
}
