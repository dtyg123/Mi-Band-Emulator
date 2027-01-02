use jni::objects::{JByteArray, JClass, JObject, JString};
use jni::sys::{jboolean, jbyteArray, jint, jlong, jlongArray, jobjectArray, jsize};
use jni::JNIEnv;
use n67_core::{
    engine::{
        files::{
            bridge::{self, FsError, VfsClient, VfsHost},
            child as guest_child, Request,
        },
        CompanionLink, Engine, EngineConfig, PowerAction, PowerState,
    },
    nand,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::{Duration, Instant};

const FILE_CALL_TIMEOUT: Duration = Duration::from_secs(30);

struct Session {
    engine: Engine,
    vfs: VfsHost,
    files_ready: Arc<AtomicBool>,
    last_frame: Option<Arc<Vec<u8>>>,
    last_error: Option<String>,
}

// The CPU, board and their shared bus never escape this session. All JNI
// access, including destruction, is serialized by the session mutex.
unsafe impl Send for Session {}

#[derive(Clone)]
struct ActiveFiles {
    handle: i64,
    client: VfsClient,
    ready: Arc<AtomicBool>,
}

struct Registry {
    next: i64,
    sessions: HashMap<i64, Arc<Mutex<Session>>>,
    active_files: Option<ActiveFiles>,
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| {
        Mutex::new(Registry { next: 1, sessions: HashMap::new(), active_files: None })
    })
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

    let result = (|| -> Result<(Session, VfsClient, Arc<AtomicBool>), String> {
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
        let (vfs_client, vfs_host) = bridge::channel();
        let files_ready = Arc::new(AtomicBool::new(false));
        let mut session = Session {
            engine: Engine::new(EngineConfig {
                firmware_bin: firmware,
                imported_ap: Some(image.ap),
                nand_image,
                font_ttf: font,
                log_path: None,
            })?,
            vfs: vfs_host,
            files_ready: files_ready.clone(),
            last_frame: None,
            last_error: None,
        };
        session.engine.boot()?;
        Ok((session, vfs_client, files_ready))
    })();

    match result {
        Ok((session, client, ready)) => {
            let mut registry = registry().lock().expect("registry lock");
            let handle = registry.next;
            registry.next += 1;
            if let Some(prev) = registry.active_files.replace(ActiveFiles { handle, client, ready }) {
                prev.ready.store(false, Ordering::Release);
                prev.client.stop();
            }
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
    let session_ref = &mut *session;
    if session_ref.engine.power_state() == PowerState::Running {
        let _ = session_ref.vfs.poll(&mut session_ref.engine);
    }
    match session_ref.engine.step() {
        Ok(()) => {
            let _ = session_ref.vfs.finish_from_engine(&mut session_ref.engine);
            let power = session_ref.engine.power_state();
            session_ref.files_ready.store(
                power == PowerState::Running && session_ref.engine.install_ready(),
                Ordering::Release,
            );
            if matches!(power, PowerState::Off | PowerState::Restarting) {
                session_ref.last_frame = None;
                session_ref.vfs.cancel_pending();
            }
            power as jint
        }
        Err(message) => {
            session_ref.files_ready.store(false, Ordering::Release);
            session_ref.vfs.cancel_pending();
            session_ref.last_error = Some(message.clone());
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
    let frame = {
        let mut session = session.lock().expect("session lock");
        let Some(bytes) = session.engine.publish_frame() else {
            return std::ptr::null_mut();
        };
        // Skip unchanged static frames in O(1) via Arc pointer equality (and
        // content equality for boards that allocate fresh buffers) so Kotlin
        // avoids ~14.5 MB/s of ByteArray allocations and idle GPU redraws.
        if session
            .last_frame
            .as_ref()
            .is_some_and(|prev| Arc::ptr_eq(prev, &bytes))
        {
            return std::ptr::null_mut();
        }
        if session.last_frame.as_deref() == Some(bytes.as_ref()) {
            session.last_frame = Some(bytes);
            return std::ptr::null_mut();
        }
        session.last_frame = Some(Arc::clone(&bytes));
        bytes
    };
    match env.byte_array_from_slice(&frame) {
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
    let mut reg = registry().lock().expect("registry lock");
    if reg.active_files.as_ref().is_some_and(|active| active.handle == handle) {
        if let Some(active) = reg.active_files.take() {
            active.ready.store(false, Ordering::Release);
            active.client.stop();
        }
    }
    reg.sessions.remove(&handle);
}

// ---------------------------------------------------------------------------
// Shared VFS bridge JNI endpoints for Android DocumentsProvider
// ---------------------------------------------------------------------------

fn active_files() -> Option<ActiveFiles> {
    let reg = registry().lock().expect("registry lock");
    reg.active_files.clone()
}

fn require_files_client(env: &mut JNIEnv<'_>) -> Option<VfsClient> {
    let Some(active) = active_files() else {
        user_error(env, "手环未运行");
        return None;
    };
    if active.client.stopped() || !active.ready.load(Ordering::Acquire) {
        user_error(env, "请等待手环启动完成");
        return None;
    }
    Some(active.client)
}

fn jstring_arg(env: &mut JNIEnv<'_>, arg: &JString<'_>) -> Option<String> {
    match env.get_string(arg) {
        Ok(value) => Some(String::from(value)),
        Err(err) => {
            user_error(env, &format!("无效的字符串参数：{err}"));
            None
        }
    }
}

fn call_alive(client: &VfsClient, deadline: Instant) -> impl FnMut() -> bool + '_ {
    move || !client.stopped() && Instant::now() < deadline
}

#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeFilesReady(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jboolean {
    let ready = active_files().is_some_and(|active| {
        !active.client.stopped() && active.ready.load(Ordering::Acquire)
    });
    ready.into()
}

/// Returns `[is_dir (0/1), size, modified_secs]`, or null when missing.
#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeFilesStat(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    path: JString<'_>,
) -> jlongArray {
    let Some(client) = require_files_client(&mut env) else { return std::ptr::null_mut() };
    let Some(path) = jstring_arg(&mut env, &path) else { return std::ptr::null_mut() };
    let mut alive = call_alive(&client, Instant::now() + FILE_CALL_TIMEOUT);
    match client.stat(path, &mut alive) {
        Ok(meta) => {
            let values = [i64::from(meta.directory), meta.size as i64, meta.modified as i64];
            match env.new_long_array(3).and_then(|arr| {
                env.set_long_array_region(&arr, 0, &values)?;
                Ok(arr)
            }) {
                Ok(arr) => arr.into_raw(),
                Err(err) => {
                    user_error(&mut env, &format!("分配文件属性数组失败：{err}"));
                    std::ptr::null_mut()
                }
            }
        }
        Err(FsError::NotFound) => std::ptr::null_mut(),
        Err(err) => {
            user_error(&mut env, err.message());
            std::ptr::null_mut()
        }
    }
}

/// Returns encoded child entries: `"{D|F}\t{size}\t{modified_secs}\t{name}"`.
#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeFilesList(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    path: JString<'_>,
) -> jobjectArray {
    let Some(client) = require_files_client(&mut env) else { return std::ptr::null_mut() };
    let Some(path) = jstring_arg(&mut env, &path) else { return std::ptr::null_mut() };
    let deadline = Instant::now() + FILE_CALL_TIMEOUT;
    let mut alive = call_alive(&client, deadline);
    let entries = match client.list(path.clone(), &mut alive) {
        Ok(entries) => entries,
        Err(err) => {
            user_error(&mut env, err.message());
            return std::ptr::null_mut();
        }
    };
    let mut rows = Vec::with_capacity(entries.len());
    for entry in entries {
        let (mut is_dir, mut size, mut modified) = (entry.directory, 0u64, 0u64);
        if let Ok(child) = guest_child(&path, &entry.name) {
            let mut alive = call_alive(&client, deadline);
            if let Ok(meta) = client.stat(child, &mut alive) {
                is_dir = meta.directory;
                size = meta.size;
                modified = meta.modified;
            }
        }
        let kind = if is_dir { 'D' } else { 'F' };
        rows.push(format!("{kind}\t{size}\t{modified}\t{}", entry.name));
    }
    let arr = match env.new_object_array(rows.len() as jsize, "java/lang/String", JObject::null()) {
        Ok(arr) => arr,
        Err(err) => {
            user_error(&mut env, &format!("分配目录数组失败：{err}"));
            return std::ptr::null_mut();
        }
    };
    for (idx, row) in rows.iter().enumerate() {
        let Ok(jrow) = env.new_string(row) else {
            user_error(&mut env, "分配目录项字符串失败");
            return std::ptr::null_mut();
        };
        if let Err(err) = env.set_object_array_element(&arr, idx as jsize, jrow) {
            user_error(&mut env, &format!("写入目录项失败：{err}"));
            return std::ptr::null_mut();
        }
    }
    arr.into_raw()
}

#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeFilesRead(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    path: JString<'_>,
) -> jbyteArray {
    let Some(client) = require_files_client(&mut env) else { return std::ptr::null_mut() };
    let Some(path) = jstring_arg(&mut env, &path) else { return std::ptr::null_mut() };
    let mut alive = call_alive(&client, Instant::now() + FILE_CALL_TIMEOUT);
    match client.read(path, &mut alive) {
        Ok(bytes) => match env.byte_array_from_slice(&bytes) {
            Ok(arr) => arr.into_raw(),
            Err(err) => {
                user_error(&mut env, &format!("分配文件缓冲区失败：{err}"));
                std::ptr::null_mut()
            }
        },
        Err(err) => {
            user_error(&mut env, err.message());
            std::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeFilesWrite(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    path: JString<'_>,
    data: JByteArray<'_>,
) {
    let Some(client) = require_files_client(&mut env) else { return };
    let Some(path) = jstring_arg(&mut env, &path) else { return };
    let bytes = match env.convert_byte_array(&data) {
        Ok(bytes) => bytes,
        Err(err) => return user_error(&mut env, &format!("读取写入数据失败：{err}")),
    };
    let mut alive = call_alive(&client, Instant::now() + FILE_CALL_TIMEOUT);
    if let Err(err) = client.write_bytes(path, bytes, true, &mut alive) {
        user_error(&mut env, err.message());
    }
}

#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeFilesMkdir(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    path: JString<'_>,
) {
    let Some(client) = require_files_client(&mut env) else { return };
    let Some(path) = jstring_arg(&mut env, &path) else { return };
    let mut alive = call_alive(&client, Instant::now() + FILE_CALL_TIMEOUT);
    if let Err(err) = client.change(Request::CreateDir(path), &mut alive) {
        user_error(&mut env, err.message());
    }
}

#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeFilesRename(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    path: JString<'_>,
    new_name: JString<'_>,
) {
    let Some(client) = require_files_client(&mut env) else { return };
    let Some(path) = jstring_arg(&mut env, &path) else { return };
    let Some(new_name) = jstring_arg(&mut env, &new_name) else { return };
    let request = if new_name.starts_with('/') {
        Request::Move { from: path, to: new_name, replace: false }
    } else {
        Request::Rename(path, new_name)
    };
    let mut alive = call_alive(&client, Instant::now() + FILE_CALL_TIMEOUT);
    if let Err(err) = client.change(request, &mut alive) {
        user_error(&mut env, err.message());
    }
}

#[no_mangle]
pub extern "system" fn Java_com_n67sim_emulator_NativeBridge_nativeFilesDelete(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    path: JString<'_>,
) {
    let Some(client) = require_files_client(&mut env) else { return };
    let Some(path) = jstring_arg(&mut env, &path) else { return };
    if path == "/" {
        return user_error(&mut env, "不能删除根目录");
    }
    let deadline = Instant::now() + FILE_CALL_TIMEOUT;
    let mut alive = call_alive(&client, deadline);
    let meta = match client.stat(path.clone(), &mut alive) {
        Ok(meta) => meta,
        Err(err) => return user_error(&mut env, err.message()),
    };
    let mut alive = call_alive(&client, deadline);
    if let Err(err) = client.delete_tree(&path, meta.directory, &mut alive) {
        user_error(&mut env, err.message());
    }
}
