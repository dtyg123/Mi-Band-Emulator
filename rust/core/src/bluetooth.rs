//! Host-side bridge for vendor-transport TX packets captured by the virtual
//! emulator. The payload format is BES-private, not standard HCI.
//!
//! [`BluetoothBridge`] is an in-memory, single-threaded handoff point between a
//! capture producer (for example, an emulator HCI send hook) and a host-side
//! consumer. Each recorded payload is stored in full in a bounded queue; when
//! that queue is full, only the oldest whole packet is evicted. Cumulative
//! counters are retained across eviction and draining.
//!
//! [`TcpBridge`] optionally exports captured TX batches as newline-delimited
//! JSON for local tools. Neither type implements a radio, RX, standard HCI
//! transport, the BLE link layer, GAP, or GATT.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Default number of recent HCI TX packets retained by a bridge.
pub const DEFAULT_HISTORY_CAPACITY: usize = 256;

/// 单个 TCP 客户端的待发送队列容量（除完整快照外，还预留实时广播余量）。
const TCP_CLIENT_CAPACITY: usize = DEFAULT_HISTORY_CAPACITY * 4;
/// 桥接同时接受的最大客户端数。
const MAX_TCP_CLIENTS: usize = 16;
/// 客户端写超时：超过即视为慢客户端并断开。
const TCP_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// One complete HCI TX payload observed by the host-side capture layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HciTxPacket {
    /// Monotonically increasing capture sequence number.
    pub sequence: u64,
    /// Guest memory address of the transmitted payload.
    pub address: u64,
    /// Complete captured payload, without truncation.
    pub bytes: Vec<u8>,
    /// Capture time in milliseconds since the UNIX epoch.
    pub timestamp_ms: u64,
}

/// Snapshot of bridge activity.
///
/// Cumulative fields include packets that have since been evicted or drained.
/// Buffered fields describe only the packets currently retained in memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BluetoothStats {
    /// Total number of calls to [`BluetoothBridge::record_packet`].
    pub total_packets: u64,
    /// Total payload bytes recorded, including evicted or drained packets.
    pub total_bytes: u64,
    /// Number of packets currently retained.
    pub buffered_packets: usize,
    /// Payload bytes currently retained.
    pub buffered_bytes: usize,
    /// Number of whole packets evicted because the bounded queue was full.
    pub dropped_packets: u64,
    /// Maximum number of packets retained in memory.
    pub capacity: usize,
    /// Timestamp of the most recently recorded packet, if any.
    pub last_timestamp_ms: Option<u64>,
    /// Sequence of the most recently recorded packet, if any.
    pub last_sequence: Option<u64>,
    /// Address of the most recently recorded packet, if any.
    pub last_address: Option<u64>,
    /// Payload length of the most recently recorded packet, if any.
    pub last_packet_len: Option<usize>,
}

/// Bounded in-memory queue connecting virtual HCI capture to a future bridge.
///
/// The bridge is intentionally single-threaded and performs no I/O. It keeps
/// complete packet payloads, not parsed BLE or GATT objects.
#[derive(Clone, Debug)]
pub struct BluetoothBridge {
    capacity: usize,
    packets: VecDeque<HciTxPacket>,
    total_packets: u64,
    total_bytes: u64,
    buffered_bytes: usize,
    dropped_packets: u64,
    last_timestamp_ms: Option<u64>,
    last_sequence: Option<u64>,
    last_address: Option<u64>,
    last_packet_len: Option<usize>,
}

impl BluetoothBridge {
    /// Create a bridge retaining [`DEFAULT_HISTORY_CAPACITY`] recent packets.
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_HISTORY_CAPACITY)
    }

    /// Create a bridge with an explicit packet-history capacity.
    ///
    /// A zero capacity is clamped to one so at least the newest packet is kept.
    pub fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            packets: VecDeque::with_capacity(capacity),
            total_packets: 0,
            total_bytes: 0,
            buffered_bytes: 0,
            dropped_packets: 0,
            last_timestamp_ms: None,
            last_sequence: None,
            last_address: None,
            last_packet_len: None,
        }
    }

    /// Record one complete HCI TX payload.
    ///
    /// If the bounded history is full, the oldest whole packet is evicted and
    /// [`BluetoothStats::dropped_packets`] is incremented. The new payload is
    /// never truncated.
    pub fn record_packet(&mut self, sequence: u64, address: u64, bytes: Vec<u8>) {
        let timestamp_ms = unix_time_ms();
        let packet_len = bytes.len();

        self.total_packets = self.total_packets.saturating_add(1);
        self.total_bytes = self
            .total_bytes
            .saturating_add(u64::try_from(packet_len).unwrap_or(u64::MAX));

        if self.packets.len() >= self.capacity {
            if let Some(oldest) = self.packets.pop_front() {
                self.buffered_bytes = self.buffered_bytes.saturating_sub(oldest.bytes.len());
                self.dropped_packets = self.dropped_packets.saturating_add(1);
            }
        }

        self.buffered_bytes = self.buffered_bytes.saturating_add(packet_len);
        self.packets.push_back(HciTxPacket {
            sequence,
            address,
            bytes,
            timestamp_ms,
        });
        self.last_timestamp_ms = Some(timestamp_ms);
        self.last_sequence = Some(sequence);
        self.last_address = Some(address);
        self.last_packet_len = Some(packet_len);
    }

    /// Remove and return all retained packets in capture order.
    ///
    /// Draining resets the buffered counts but preserves cumulative totals and
    /// the most-recent-packet summary.
    pub fn drain_packets(&mut self) -> Vec<HciTxPacket> {
        let packets = self.packets.drain(..).collect();
        self.buffered_bytes = 0;
        packets
    }

    /// Clear retained packets and reset all cumulative statistics.
    ///
    /// The configured history capacity is unchanged.
    #[cfg(test)]
    pub fn clear_history(&mut self) {
        self.packets.clear();
        self.total_packets = 0;
        self.total_bytes = 0;
        self.buffered_bytes = 0;
        self.dropped_packets = 0;
        self.last_timestamp_ms = None;
        self.last_sequence = None;
        self.last_address = None;
        self.last_packet_len = None;
    }

    /// Return a snapshot of current counters and recent-packet metadata.
    pub fn stats(&self) -> BluetoothStats {
        BluetoothStats {
            total_packets: self.total_packets,
            total_bytes: self.total_bytes,
            buffered_packets: self.packets.len(),
            buffered_bytes: self.buffered_bytes,
            dropped_packets: self.dropped_packets,
            capacity: self.capacity,
            last_timestamp_ms: self.last_timestamp_ms,
            last_sequence: self.last_sequence,
            last_address: self.last_address,
            last_packet_len: self.last_packet_len,
        }
    }

    /// Number of packets currently retained.
    pub fn len(&self) -> usize {
        self.packets.len()
    }

    /// Whether no packets are currently retained.
    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    /// Maximum number of packets retained in memory.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Borrow the most recent retained packet, if any.
    pub fn latest(&self) -> Option<&HciTxPacket> {
        self.packets.back()
    }
}

impl Default for BluetoothBridge {
    fn default() -> Self {
        Self::new()
    }
}

/// Serialize packets as one compact JSON array line without a trailing newline.
///
/// Payloads are encoded as lowercase hexadecimal in `bytes_hex`, so every byte
/// is preserved. `length` is the original payload length in bytes.
pub fn json_line(packets: &[HciTxPacket]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";

    let cap = packets
        .iter()
        .fold(2usize, |acc, p| acc.saturating_add(96).saturating_add(p.bytes.len().saturating_mul(2)));
    let mut out = String::with_capacity(cap);
    out.push('[');
    for (index, packet) in packets.iter().enumerate() {
        if index != 0 {
            out.push(',');
        }
        let _ = write!(
            &mut out,
            "{{\"sequence\":{},\"address\":{},\"timestamp_ms\":{},\"length\":{},\"bytes_hex\":\"",
            packet.sequence,
            packet.address,
            packet.timestamp_ms,
            packet.bytes.len()
        );
        for &byte in &packet.bytes {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
        out.push_str("\"}");
    }
    out.push(']');
    out
}

/// 宿主侧 TCP 桥接服务器：把捕获到的 HCI TX 包以 JSON 行实时推给已连接的客户端。
///
/// 每条消息为 [`json_line`] 输出（一个包批次数组）加一个换行符。新客户端连接时
/// 先收到最近的历史快照，再接收实时广播；快照注册与广播共用同一把锁，因此每条
/// 行对每个客户端恰好送达一次。慢客户端（通道满或写超时）和断线客户端会被自动
/// 注销；本桥接只导出 TX，不读取客户端指令。
pub struct TcpBridge {
    state: Arc<Mutex<BridgeState>>,
    alive: Arc<AtomicBool>,
    local: Option<SocketAddr>,
    listener: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct BridgeState {
    history: VecDeque<Arc<str>>,
    clients: HashMap<usize, mpsc::SyncSender<Arc<str>>>,
    next_id: usize,
}

impl TcpBridge {
    /// 在 `addr`（如 `127.0.0.1:4567` 或 `:4567`）启动监听并接受客户端连接。
    /// 只允许本机回环地址，避免把 HCI 记录暴露到局域网。
    pub fn start(addr: &str) -> Result<Self, String> {
        let bind = loopback_bind_addr(addr)?;
        let listener = TcpListener::bind(bind)
            .map_err(|e| format!("无法监听蓝牙桥接端口 {bind}: {e}"))?;
        let local = listener
            .local_addr()
            .map_err(|e| format!("无法获取桥接监听地址: {e}"))?;
        listener.set_nonblocking(true).map_err(|e| format!("无法配置桥接监听器: {e}"))?;
        let state = Arc::new(Mutex::new(BridgeState::default()));
        let alive = Arc::new(AtomicBool::new(true));
        let accept_state = Arc::clone(&state);
        let accept_alive = Arc::clone(&alive);
        let worker = std::thread::Builder::new()
            .name("n67-bt-bridge".into())
            .spawn(move || {
                while accept_alive.load(Ordering::Acquire) {
                    let Ok((stream, _)) = listener.accept() else {
                        std::thread::park_timeout(Duration::from_millis(20));
                        continue;
                    };
                    if stream.set_nonblocking(false).is_err() {
                        continue;
                    }
                    let (sender, receiver) = mpsc::sync_channel(TCP_CLIENT_CAPACITY);
                    let id = {
                        let Ok(mut guard) = accept_state.lock() else {
                            break;
                        };
                        if guard.clients.len() >= MAX_TCP_CLIENTS {
                            continue;
                        }
                        let id = guard.next_id;
                        guard.next_id += 1;
                        guard.clients.insert(id, sender.clone());
                        // 历史至多 DEFAULT_HISTORY_CAPACITY 行，通道容量相同，
                        // 因此快照装入不会因通道满而失败或阻塞。
                        for line in guard.history.iter() {
                            let _ = sender.try_send(line.clone());
                        }
                        id
                    };
                    spawn_client(Arc::clone(&accept_state), stream, id, receiver);
                }
            })
            .map_err(|e| format!("无法启动蓝牙桥接线程: {e}"))?;
        println!("蓝牙桥接已启动: {local}");
        Ok(Self {
            state,
            alive,
            local: Some(local),
            listener: Some(worker),
        })
    }

    /// 实际监听地址（`addr` 为 `:0` 时可据此取得端口）。
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.local
    }

    /// 当前已连接客户端数量（诊断与测试用）。
    #[cfg(test)]
    pub fn client_count(&self) -> usize {
        self.state
            .lock()
            .map(|guard| guard.clients.len())
            .unwrap_or(0)
    }

    /// 向所有已连接客户端广播一行 JSON，并写入历史，保证后续客户端能收到快照。
    pub fn broadcast(&self, line: &str) {
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        let shared: Arc<str> = Arc::from(line);
        if guard.history.len() >= DEFAULT_HISTORY_CAPACITY {
            guard.history.pop_front();
        }
        guard.history.push_back(Arc::clone(&shared));
        // 单一状态锁内完成广播与清理，快照与实时推送不存在重复窗口。
        guard
            .clients
            .retain(|_, sender| sender.try_send(Arc::clone(&shared)).is_ok());
    }
}

impl Drop for TcpBridge {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        if let Some(worker) = self.listener.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
        // Dropping the senders wakes idle writers, which shut down both sides
        // of their streams. A subsequent session can reuse the listener port.
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clients.clear();
    }
}

/// 为一个客户端建立写线程（推送队列数据）与读线程（检测对端断线）。
fn spawn_client(
    state: Arc<Mutex<BridgeState>>,
    stream: TcpStream,
    id: usize,
    receiver: mpsc::Receiver<Arc<str>>,
) {
    let read_stream = match stream.try_clone() {
        Ok(stream) => stream,
        Err(_) => {
            unregister_client(&state, id);
            return;
        }
    };
    let write_state = Arc::clone(&state);
    let write_result = std::thread::Builder::new()
        .name(format!("n67-bt-writer-{id}"))
        .spawn(move || {
            let mut writer = stream;
            // 写超时把卡死的慢客户端转化为一次可恢复的写错误，而不是永久泄漏。
            let _ = writer.set_write_timeout(Some(TCP_WRITE_TIMEOUT));
            let mut frame = Vec::new();
            for line in receiver {
                frame.clear();
                frame.extend_from_slice(line.as_bytes());
                frame.push(b'\n');
                if writer
                    .write_all(&frame)
                    .and_then(|_| writer.flush())
                    .is_err()
                {
                    break;
                }
            }
            let _ = writer.shutdown(Shutdown::Both);
            unregister_client(&write_state, id);
        });
    if write_result.is_err() {
        unregister_client(&state, id);
        return;
    }
    let read_state = Arc::clone(&state);
    let _ = std::thread::Builder::new()
        .name(format!("n67-bt-reader-{id}"))
        .spawn(move || {
            let mut reader = read_stream;
            let mut scratch = [0u8; 64];
            // 无流量断线只能靠读半区发现；EOF 或读错误都视为客户端断开。
            loop {
                match reader.read(&mut scratch) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => continue,
                }
            }
            unregister_client(&read_state, id);
        });
}

fn unregister_client(state: &Arc<Mutex<BridgeState>>, id: usize) {
    if let Ok(mut guard) = state.lock() {
        guard.clients.remove(&id);
    }
}

fn unix_time_ms() -> u64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
        Err(_) => 0,
    }
}

fn loopback_bind_addr(addr: &str) -> Result<SocketAddr, String> {
    let normalized = if addr.starts_with(':') {
        format!("127.0.0.1{addr}")
    } else {
        addr.to_string()
    };
    let resolved = normalized
        .to_socket_addrs()
        .map_err(|e| format!("无法监听蓝牙桥接端口 {normalized}: {e}"))?
        .next()
        .ok_or_else(|| format!("无法监听蓝牙桥接端口 {normalized}: 地址无效"))?;
    if !resolved.ip().is_loopback() {
        return Err(format!("蓝牙桥接只允许本机回环地址，收到 {resolved}"));
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicBool;
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Duration;

    #[test]
    fn new_uses_default_capacity() {
        let bridge = BluetoothBridge::new();
        assert_eq!(bridge.capacity(), DEFAULT_HISTORY_CAPACITY);
        assert!(bridge.is_empty());
        assert_eq!(
            bridge.stats(),
            BluetoothStats {
                capacity: DEFAULT_HISTORY_CAPACITY,
                ..BluetoothStats::default()
            }
        );
    }

    #[test]
    fn records_complete_payload_and_drains_in_order() {
        let mut bridge = BluetoothBridge::with_capacity(2);
        bridge.record_packet(0x1000, 0x1000, vec![0x01, 0x00, 0xff]);
        bridge.record_packet(0x2000, 0x2000, Vec::new());

        let packets = bridge.drain_packets();
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].address, 0x1000);
        assert_eq!(packets[0].bytes, vec![0x01, 0x00, 0xff]);
        assert!(packets[0].timestamp_ms > 0);
        assert_eq!(packets[1].address, 0x2000);
        assert!(packets[1].bytes.is_empty());

        let stats = bridge.stats();
        assert_eq!(stats.total_packets, 2);
        assert_eq!(stats.total_bytes, 3);
        assert_eq!(stats.buffered_packets, 0);
        assert_eq!(stats.buffered_bytes, 0);
        assert_eq!(stats.dropped_packets, 0);
        assert_eq!(stats.last_address, Some(0x2000));
        assert_eq!(stats.last_packet_len, Some(0));
    }

    #[test]
    fn overflow_evicts_oldest_without_truncating_payload() {
        let mut bridge = BluetoothBridge::with_capacity(2);
        let large_payload = vec![0xaa; 1024];
        bridge.record_packet(1, 1, large_payload.clone());
        bridge.record_packet(2, 2, vec![0xbb]);
        bridge.record_packet(3, 3, vec![0xcc, 0xdd]);

        let packets = bridge.drain_packets();
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].address, 2);
        assert_eq!(packets[0].bytes, vec![0xbb]);
        assert_eq!(packets[1].address, 3);
        assert_eq!(packets[1].bytes, vec![0xcc, 0xdd]);

        let stats = bridge.stats();
        assert_eq!(stats.total_packets, 3);
        assert_eq!(stats.total_bytes, 1027);
        assert_eq!(stats.dropped_packets, 1);
        assert_eq!(stats.last_address, Some(3));
        assert_eq!(stats.last_packet_len, Some(2));
        assert!(large_payload.iter().all(|byte| *byte == 0xaa));
    }

    #[test]
    fn clear_history_resets_counters_and_buffer() {
        let mut bridge = BluetoothBridge::with_capacity(1);
        bridge.record_packet(7, 7, vec![1, 2, 3]);
        bridge.record_packet(8, 8, vec![4]);
        bridge.clear_history();

        assert!(bridge.is_empty());
        assert_eq!(bridge.capacity(), 1);
        assert_eq!(
            bridge.stats(),
            BluetoothStats {
                capacity: 1,
                ..BluetoothStats::default()
            }
        );
    }

    #[test]
    fn zero_capacity_is_clamped_to_one() {
        let mut bridge = BluetoothBridge::with_capacity(0);
        bridge.record_packet(1, 1, vec![1]);
        bridge.record_packet(2, 2, vec![2]);

        assert_eq!(bridge.capacity(), 1);
        assert_eq!(bridge.len(), 1);
        assert_eq!(bridge.latest().map(|packet| packet.address), Some(2));
        assert_eq!(bridge.stats().dropped_packets, 1);
    }

    #[test]
    fn json_line_preserves_payload() {
        let packets = [HciTxPacket {
            sequence: 7,
            address: 0x1234,
            bytes: vec![0x00, 0xab, 0xff],
            timestamp_ms: 42,
        }];

        assert_eq!(
            json_line(&packets),
            r#"[{"sequence":7,"address":4660,"timestamp_ms":42,"length":3,"bytes_hex":"00abff"}]"#
        );
        assert_eq!(json_line(&[]), "[]");
    }

    fn connect(bridge: &TcpBridge) -> TcpStream {
        let stream = TcpStream::connect(bridge.local_addr().unwrap()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
    }

    fn read_line(reader: &mut BufReader<TcpStream>) -> String {
        let mut line = String::new();
        let count = reader.read_line(&mut line).unwrap();
        assert!(count > 0, "bridge closed before expected line");
        assert!(line.ends_with('\n'));
        line.pop();
        line
    }

    #[test]
    fn tcp_snapshot_then_live_broadcast_delivers_each_line_once() {
        let bridge = TcpBridge::start(":0").unwrap();
        bridge.broadcast("one");
        bridge.broadcast("two");
        bridge.broadcast("three");
        let stream = connect(&bridge);
        let mut reader = BufReader::new(stream);
        bridge.broadcast("four");

        let lines: Vec<_> = (0..4).map(|_| read_line(&mut reader)).collect();
        assert_eq!(lines, ["one", "two", "three", "four"]);
    }

    #[test]
    fn tcp_full_history_snapshot_allows_immediate_live_broadcast() {
        let bridge = TcpBridge::start(":0").unwrap();
        for index in 0..DEFAULT_HISTORY_CAPACITY {
            bridge.broadcast(&format!("history-{index}"));
        }
        let stream = connect(&bridge);
        let mut reader = BufReader::new(stream);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while bridge.client_count() != 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "client not registered"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        bridge.broadcast("live");

        for index in 0..DEFAULT_HISTORY_CAPACITY {
            assert_eq!(read_line(&mut reader), format!("history-{index}"));
        }
        assert_eq!(read_line(&mut reader), "live");
        assert_eq!(bridge.client_count(), 1);
    }

    #[test]
    fn tcp_concurrent_broadcasts_deliver_each_line_exactly_once() {
        let bridge = Arc::new(TcpBridge::start(":0").unwrap());
        let stream = connect(&bridge);
        let mut reader = BufReader::new(stream);
        let mut handles = Vec::new();
        for worker in 0..4 {
            let bridge_ref = Arc::clone(&bridge);
            handles.push(std::thread::spawn(move || {
                for index in 0..50 {
                    bridge_ref.broadcast(&format!("{worker}:{index}"));
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let mut lines = Vec::new();
        for _ in 0..200 {
            lines.push(read_line(&mut reader));
        }
        lines.sort();
        let mut expected: Vec<_> = (0..4)
            .flat_map(|worker| (0..50).map(move |index| format!("{worker}:{index}")))
            .collect();
        expected.sort();
        assert_eq!(lines, expected);
    }

    #[test]
    fn tcp_disconnect_removes_client_entry() {
        let bridge = TcpBridge::start(":0").unwrap();
        let stream = connect(&bridge);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while bridge.client_count() != 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "client not registered"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(stream);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while bridge.client_count() != 0 {
            assert!(std::time::Instant::now() < deadline, "client not removed");
            std::thread::sleep(Duration::from_millis(5));
        }
        // 断线后的广播应正常写入历史，不应 panic。
        bridge.broadcast("after-disconnect");
    }

    #[test]
    fn tcp_full_client_queue_is_dropped_without_blocking() {
        let state = Arc::new(Mutex::new(BridgeState::default()));
        let (sender, _receiver) = mpsc::sync_channel(1);
        sender.try_send(Arc::from("already-queued")).unwrap();
        state.lock().unwrap().clients.insert(7, sender);
        let bridge = TcpBridge {
            state: Arc::clone(&state),
            alive: Arc::new(AtomicBool::new(true)),
            local: None,
            listener: None,
        };
        bridge.broadcast("new-line");
        assert_eq!(bridge.client_count(), 0);
        assert_eq!(state.lock().unwrap().history.back().map(AsRef::as_ref), Some("new-line"));
    }

    #[test]
    fn closing_a_board_disconnects_idle_clients() {
        let bridge = TcpBridge::start(":0").unwrap();
        let mut reader = BufReader::new(connect(&bridge));
        bridge.broadcast("connected");
        assert_eq!(read_line(&mut reader), "connected");
        drop(bridge);
        let mut line = String::new();
        assert_eq!(reader.read_line(&mut line).unwrap(), 0);
    }

    #[test]
    fn tcp_port_conflict_is_reported() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        assert!(TcpBridge::start(&addr).is_err());
    }

    #[test]
    fn tcp_invalid_address_is_reported() {
        assert!(TcpBridge::start("not-an-address").is_err());
    }

    #[test]
    fn tcp_rejects_non_loopback_bind() {
        match TcpBridge::start("0.0.0.0:0") {
            Err(error) => assert!(error.contains("回环"), "{error}"),
            Ok(_) => panic!("non-loopback bind should be rejected"),
        }
    }

    #[test]
    fn tcp_accepts_explicit_loopback_bind() {
        let bridge = TcpBridge::start("127.0.0.1:0").unwrap();
        assert!(bridge.local_addr().unwrap().ip().is_loopback());
    }
}
