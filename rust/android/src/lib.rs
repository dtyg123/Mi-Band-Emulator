use jni::objects::{JClass, JString};
use jni::sys::{jbyteArray, jint, jlong};
use jni::JNIEnv;
use n67_core::{engine::{CompanionLink, Engine, EngineConfig, PowerAction}, nand};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

struct Session {
    engine: Engine,
    last_error: Option<String>,
}

// The CPU, board and their shared bus never escape this session. All JNI
// access, including destruction, is serialized by the session mutex.
unsafe impl Send for Session {}

struct Registry {
    next: i64,
    sessions: HashMap<i64, Arc<Mutex<Session>>>,
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| Mutex::new(Registry { next: 1, sessions: HashMap::new() }))
}

fn user_error(env: &mut JNIEnv<'_>, message: &str) {
    let _ = env.throw_new("java/lang/IllegalStateException", message);
}

/// The Android document picker copies the selected stream to an app-private file.
#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeImportSystem(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    source: JString<'_>,
    destination: JString<'_>,
    reference: JString<'_>,
) {
    let result = (|| -> Result<(), String> {
        let source = String::from(env.get_string(&source).map_err(|e| e.to_string())?);
        let destination = String::from(env.get_string(&destination).map_err(|e| e.to_string())?);
        let reference = String::from(env.get_string(&reference).map_err(|e| e.to_string())?);
        let base = (!reference.is_empty()).then(|| std::path::Path::new(&reference));
        n67_core::extract::install_system(source.as_ref(), destination.as_ref(), base)
    })();
    if let Err(message) = result {
        user_error(&mut env, &message);
    }
}

/// Start an engine. `root` is an absolute path to an exploded app directory
/// containing `guest/data/ota/app/vela_ap.bin` and `guest/system`.
/// Returns 0 on failure (exception already thrown).
#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeStart(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    root: JString<'_>,
) -> jlong {
    let root = match env.get_string(&root) {
        Ok(value) => String::from(value),
        Err(err) => {
            user_error(&mut env, &format!("bad root argument: {err}"));
            return 0;
        }
    };
    let root = PathBuf::from(root);

    let result = (|| -> Result<Session, String> {
        let firmware = root.join("guest").join("data").join("ota").join("app").join("vela_ap.bin");
        let (image, _) = n67_core::import::prepare(&root, None, false)?;
        let system = image.system;
        let font = system.join("font").join("MiSans-Medium.ttf");
        if !font.is_file() {
            return Err(format!("missing font {}", font.display()));
        }
        let nand_image = match image.resource {
            Some(romfs) => romfs,
            None => nand::create_file_source(&system, &root)?,
        };
        let mut session = Session {
            engine: Engine::new(EngineConfig {
                firmware_bin: firmware,
                imported_ap: Some(image.ap),
                nand_image,
                font_ttf: font,
                log_path: None,
            })?,
            last_error: None,
        };
        session.engine.boot()?;
        Ok(session)
    })();

    match result {
        Ok(session) => {
            let mut registry = registry().lock().expect("registry lock");
            let handle = registry.next;
            registry.next += 1;
            registry.sessions.insert(handle, Arc::new(Mutex::new(session)));
            handle
        }
        Err(message) => {
            user_error(&mut env, &message);
            0
        }
    }
}

fn handle_session(
    env: &mut JNIEnv<'_>,
    handle: jlong,
) -> Option<Arc<Mutex<Session>>> {
    let registry = registry().lock().expect("registry lock");
    let session = registry.sessions.get(&handle).cloned();
    match session {
        Some(session) => Some(session),
        None => {
            user_error(env, &format!("unknown engine handle {handle}"));
            None
        }
    }
}

/// Use the same AP the engine actually booted, including restored systems.
#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeFirmwareLabel(
    mut env: JNIEnv<'_>, _class: JClass<'_>, handle: jlong,
) -> jni::sys::jstring {
    let Some(session) = handle_session(&mut env, handle) else { return std::ptr::null_mut() };
    let label = session.lock().expect("session lock").engine.firmware().to_string();
    match env.new_string(label) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Returns PowerState, or -1 with an exception on emulation failure.
#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeStep(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jint {
    let Some(session) = handle_session(&mut env, handle) else {
        return -1;
    };
    let mut session = session.lock().expect("session lock");
    if let Some(error) = session.last_error.clone() {
        user_error(&mut env, &error);
        return -1;
    }
    match session.engine.step() {
        Ok(()) => session.engine.power_state() as jint,
        Err(message) => {
            session.last_error = Some(message.clone());
            user_error(&mut env, &message);
            -1
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativePower(
    mut env: JNIEnv<'_>, _class: JClass<'_>, handle: jlong, command: jint,
) {
    let Some(session) = handle_session(&mut env, handle) else { return };
    let action = match command {
        0 => PowerAction::On,
        1 => PowerAction::Off,
        2 => PowerAction::Restart,
        _ => return user_error(&mut env, "unknown power command"),
    };
    session.lock().expect("session lock").engine.request_power(action);
}

/// Returns the latest published BGR frame as a byte array, or an empty array
/// when there is no new frame yet.
#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeTakeFrame(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jbyteArray {
    let Some(session) = handle_session(&mut env, handle) else {
        return std::ptr::null_mut();
    };
    let frame = session.lock().expect("session lock").engine.publish_frame();
    let Some(bytes) = frame else {
        return std::ptr::null_mut();
    };
    match env.byte_array_from_slice(&bytes) {
        Ok(array) => array.into_raw(),
        Err(err) => {
            user_error(&mut env, &format!("frame alloc failed: {err}"));
            std::ptr::null_mut()
        }
    }
}

/// Touch events use the same codes as the desktop build: 2 press, 4 move,
/// 8 release. Coordinates are 336x480 device pixels.
#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeTouch(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    x: jint,
    y: jint,
    event: jint,
) {
    let Some(session) = handle_session(&mut env, handle) else {
        return;
    };
    session.lock().expect("session lock").engine.push_touch(x, y, event as u8);
}

/// Custom clock in seconds since 1970-01-01; pass -1 to follow the host.
#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeSetTime(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    custom_epoch_seconds: jlong,
) {
    let Some(session) = handle_session(&mut env, handle) else {
        return;
    };
    session
        .lock()
        .expect("session lock")
        .engine
        .set_time_bridge((custom_epoch_seconds >= 0).then_some(custom_epoch_seconds));
}

/// Custom battery percentage 0-100; pass -1 to follow the host.
#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeSetBattery(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    custom_percent: jint,
) {
    let Some(session) = handle_session(&mut env, handle) else {
        return;
    };
    session
        .lock()
        .expect("session lock")
        .engine
        .set_battery_bridge((custom_percent >= 0).then_some(custom_percent as u8));
}

/// Simulate a Bluetooth pairing session (true = paired, false = unpaired).
#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeSimulatePairing(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    paired: jni::sys::jboolean,
) {
    let Some(session) = handle_session(&mut env, handle) else {
        return;
    };
    session.lock().expect("session lock").engine.simulate_pairing(paired != 0);
}

#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeCompanion(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    link: jint,
    steps: jint,
    goal: jint,
    find: jint,
) {
    let Some(session) = handle_session(&mut env, handle) else { return };
    let mut session = session.lock().expect("session lock");
    let engine = &mut session.engine;
    match link {
        0 => engine.set_companion_link(CompanionLink::Unpaired),
        1 => engine.set_companion_link(CompanionLink::Connected),
        2 => engine.set_companion_link(CompanionLink::Offline),
        _ => (),
    }
    if steps >= 0 { engine.set_companion_steps(steps as u32); }
    if goal >= 0 { engine.sync_companion_goal(goal.clamp(1000, 20000) as u16); }
    if find >= 0 { engine.find_band(find != 0); }
}

#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeCompanionApplied(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jni::sys::jboolean {
    let Some(session) = handle_session(&mut env, handle) else { return 0 };
    let applied = session.lock().expect("session lock").engine.companion_applied();
    applied.into()
}

#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeFindingBand(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jni::sys::jboolean {
    let Some(session) = handle_session(&mut env, handle) else { return 0 };
    let active = session.lock().expect("session lock").engine.finding_band();
    active.into()
}

#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeStats(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jni::sys::jstring {
    let Some(session) = handle_session(&mut env, handle) else {
        return env.new_string("").expect("empty string").into_raw();
    };
    let stats = session.lock().expect("session lock").engine.stats();
    env.new_string(&stats)
        .map(|s| s.into_raw())
        .unwrap_or_else(|_| env.new_string("stats unavailable").unwrap().into_raw())
}

#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeClose(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) {
    // Keep the Arc alive until this returns; the engine is dropped when the
    // caller releases the last reference.
    let _ = handle_session(&mut env, handle);
    registry().lock().expect("registry lock").sessions.remove(&handle);
}
