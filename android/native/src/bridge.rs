//! 低频命令用 JSON，媒体包拷到 JVM 调用方持有的 DirectByteBuffer。
//! 不跨 JNI 保存局部引用，也不在 Tokio 线程反调界面。
use crate::Core;
use anyhow::{Context, Result, ensure};
use jni::{
    Env, EnvUnowned,
    errors::ThrowRuntimeExAndDefault,
    objects::{JByteBuffer, JLongArray, JObject, JString},
    sys::{jboolean, jint, jlong, jstring},
};
use serde_json::{Value, json};
use std::{ptr, sync::OnceLock, time::Duration};
use stream_proto::{InputEvent, MouseButton};

static CORE: OnceLock<Core> = OnceLock::new();

fn core() -> Result<&'static Core> {
    CORE.get().context("主控端尚未初始化")
}

fn reply(mut env: EnvUnowned, run: impl FnOnce(&mut Env) -> Result<Value>) -> jstring {
    env.with_env(|env| -> jni::errors::Result<_> {
        let value = run(env).unwrap_or_else(|error| json!({"error": format!("{error:#}")}));
        Ok(env.new_string(value.to_string())?.into_raw())
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_ggyc_android_Native_init(
    env: EnvUnowned,
    _native: JObject,
    _app: JObject,
    path: JString,
) -> jstring {
    reply(env, |env| {
        static INIT: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
        let _guard = INIT.lock();
        if CORE.get().is_none() {
            let dir: String = path.try_to_string(env)?;
            let core = Core::open(dir.into())?;
            #[cfg(target_os = "android")]
            {
                // iroh 的 Android 系统 DNS 解析器需要应用上下文。全局引用与进程同寿命。
                static APP: OnceLock<jni::objects::Global<JObject<'static>>> = OnceLock::new();
                let vm = env.get_java_vm()?;
                let context = env.new_global_ref(&_app)?;
                let native = env.new_global_ref(&_native)?;
                let opener = vm.clone();
                file_transfer::fs::set_source_opener(move |uri| open_source(&opener, &native, uri));
                rustls_platform_verifier::android::init_with_env(env, _app)?;
                if APP.set(context).is_ok() {
                    // SAFETY: JavaVM 和保存在 APP 中的 Application 都在进程结束前有效。
                    unsafe {
                        ndk_context::initialize_android_context(
                            vm.get_raw().cast(),
                            APP.get().unwrap().as_raw().cast(),
                        );
                    }
                }
            }
            let _ = CORE.set(core);
        }
        core()?.request(crate::Request::Info)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_ggyc_android_Native_call(
    env: EnvUnowned,
    _this: JObject,
    request: JString,
) -> jstring {
    reply(env, |env| {
        let raw: String = request.try_to_string(env)?;
        core()?.request(serde_json::from_str(&raw)?)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_ggyc_android_Native_next(
    env: EnvUnowned,
    _this: JObject,
    id: jlong,
) -> jstring {
    reply(env, |_| {
        let job = core()?
            .jobs
            .lock()
            .get(&id)
            .cloned()
            .context("任务已结束")?;
        Ok(job.events.next().unwrap_or_else(|| json!({})))
    })
}

/// 请系统打开选择器给的文件。只在读写文件的后台线程上调用，不经过界面线程。
#[cfg(target_os = "android")]
fn open_source(vm: &jni::JavaVM, native: &jni::objects::Global<JObject<'static>>, uri: &str) -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    let fd = vm
        .attach_current_thread(|env| -> jni::errors::Result<i32> {
            let uri = env.new_string(uri)?;
            env.call_method(native, jni::jni_str!("openSource"), jni::jni_sig!("(Ljava/lang/String;)I"), &[(&uri).into()])?.i()
        })
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let fd = crate::files::opened(fd)?;
    // SAFETY: Kotlin 侧已经 detachFd，这个描述符归这里所有。
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

fn input(kind: i32, a: i32, b: i32) -> Option<InputEvent> {
    Some(match kind {
        1 => InputEvent::MouseMove {
            x: a.try_into().ok()?,
            y: b.try_into().ok()?,
        },
        2 => InputEvent::MouseButton {
            button: MouseButton::from_u8(a.try_into().ok()?)?,
            down: b != 0,
        },
        3 => InputEvent::Wheel {
            dx: a.try_into().ok()?,
            dy: b.try_into().ok()?,
        },
        4 => InputEvent::Key {
            hid: a.try_into().ok()?,
            down: b != 0,
        },
        5 => InputEvent::ReleaseAll,
        _ => return None,
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_ggyc_android_Native_input(
    _env: EnvUnowned,
    _this: JObject,
    id: jlong,
    kind: jint,
    a: jint,
    b: jint,
) -> jboolean {
    let Some(event) = input(kind, a, b) else {
        return false;
    };
    CORE.get()
        .and_then(|c| c.media(id))
        .is_some_and(|m| m.send(event))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_ggyc_android_Native_decoded(
    _env: EnvUnowned,
    _this: JObject,
    id: jlong,
    frame: jlong,
    capture_us: jlong,
    elapsed_us: jlong,
) {
    if let Some(media) = CORE.get().and_then(|c| c.media(id)) {
        media.decoded(frame as u32, capture_us as u64, elapsed_us.max(0) as u64)
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_ggyc_android_Native_read(
    mut env: EnvUnowned,
    _this: JObject,
    id: jlong,
    audio: jboolean,
    buffer: JByteBuffer,
    meta: JLongArray,
    timeout_ms: jint,
) -> jint {
    let outcome = env
        .with_env(|env| -> Result<i32> {
            let media = core()?.media(id).context("会话已关闭")?;
            let timeout = Duration::from_millis(timeout_ms.clamp(0, 100) as u64);
            let Some(packet) = media.take(audio, timeout) else {
                return Ok(0);
            };
            let len = packet.data.len();
            if len > env.get_direct_buffer_capacity(&buffer)? {
                return Ok(-2);
            }
            ensure!(meta.len(env)? >= 6, "帧描述缓冲区不足");
            meta.set_region(env, 0, &packet.meta)?;
            let dest = env.get_direct_buffer_address(&buffer)?;
            // SAFETY: 调用方创建独占可写的直接缓冲区，容量已检查。数据源为 Rust 自有的 Bytes。
            unsafe { ptr::copy_nonoverlapping(packet.data.as_ptr(), dest, len) }
            Ok(len.try_into()?)
        })
        .into_outcome();
    match outcome {
        jni::Outcome::Ok(len) => len,
        _ => -1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn input_uses_the_existing_wire_format() {
        assert_eq!(input(1, 65535, 0).unwrap().encode(), [1, 255, 255, 0, 0]);
        assert_eq!(input(3, -120, 120).unwrap().encode(), [3, 255, 136, 0, 120]);
        assert_eq!(input(4, 0xe3, 1).unwrap().encode(), [4, 0, 0xe3, 1, 0]);
        assert_eq!(input(5, 0, 0), Some(InputEvent::ReleaseAll));
        assert_eq!(input(2, 5, 1), None);
        assert_eq!(input(1, -1, 0), None);
    }
}
