//! Зв'язок із «PDF Майстернею» через іменований канал `\\.\pipe\PdfWorkstationIPC`
//! (JSON Lines; протокол описано в `docs/IPC.md` та `docs/AUTOMATION.md` проєкту «PDF Майстерня»).
//!
//! Документ у сценарії зазвичай відкриває стороння програма (меню пошти -> Enter), тому монітор
//! слухає події ВСІХ документів і веде їхній журнал, а кроки «Очікувати відкриття / закриття»
//! шукають потрібний документ у цьому журналі. Подія може прийти раніше, ніж на неї почнуть чекати.

use parking_lot::{Condvar, Mutex};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Pipes::PeekNamedPipe;

pub const DEFAULT_PIPE_NAME: &str = "PdfWorkstationIPC";

const POLL_INTERVAL: Duration = Duration::from_millis(20);
const RECONNECT_INTERVAL: Duration = Duration::from_millis(50);
/// Скільки канал може бути відсутнім, перш ніж вважати програму (а отже, й документи) закритою.
const GONE_AFTER: Duration = Duration::from_secs(5);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
/// Як часто звіряти журнал зі списком відкритих документів: страховка від загублених подій.
const RESYNC_INTERVAL: Duration = Duration::from_secs(5);

/// Ім'я каналу: явно задане в автоматизаторі -> `pipe_name` з налаштувань «PDF Майстерні» -> типове.
pub fn resolve_pipe_name(configured: &str) -> String {
    let configured = configured.trim();
    if !configured.is_empty() {
        return configured.to_string();
    }
    std::env::var("APPDATA")
        .ok()
        .map(|dir| PathBuf::from(dir).join(r"PdfWorkstation\settings.json"))
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|raw| serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')).ok())
        .and_then(|v| v["pipe_name"].as_str().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_PIPE_NAME.to_string())
}

/// Стан одного документа. Числа — порядкові номери подій у журналі.
#[derive(Debug, Clone, Default)]
pub struct DocRecord {
    pub doc_id: String,
    pub pid: u32,
    pub path: String,
    /// Де файл лежить після закриття; `None`, якщо зв'язок обірвався і місце невідоме.
    pub final_path: Option<String>,
    pub ready_seq: Option<u64>,
    pub closed_seq: Option<u64>,
    pub failed: Option<(u64, String)>,
}

impl DocRecord {
    pub fn file_name(&self) -> String {
        let path = self.final_path.as_deref().unwrap_or(&self.path);
        path.rsplit(['\\', '/']).next().unwrap_or(path).to_string()
    }
}

/// Журнал документів і правила, за якими крок сценарію впізнає «свій» документ.
#[derive(Debug, Default)]
pub struct PdfJournal {
    seq: u64,
    docs: Vec<DocRecord>,
    /// Документи, відкриття / закриття яких уже дочекався попередній крок.
    opened_taken: HashSet<String>,
    closed_taken: HashSet<String>,
    /// Документи, яких дочекався крок «відкриття» і які ще не «закрито» кроком «закриття».
    tracked: Vec<String>,
    /// Початок поточного блоку дій (див. `begin_action`).
    block_start: u64,
    in_block: bool,
    connected: bool,
}

impl PdfJournal {
    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    fn doc_mut(&mut self, doc_id: &str) -> &mut DocRecord {
        if let Some(pos) = self.docs.iter().position(|d| d.doc_id == doc_id) {
            return &mut self.docs[pos];
        }
        self.docs.push(DocRecord {
            doc_id: doc_id.to_string(),
            ..Default::default()
        });
        self.docs.last_mut().unwrap()
    }

    /// Обробляє рядок-подію каналу. Невідомі події й поля пропускаються.
    pub fn apply_event(&mut self, event: &Value) {
        let (Some(name), Some(doc_id)) = (event["event"].as_str(), event["doc_id"].as_str()) else {
            return;
        };
        let seq = self.next_seq();
        let doc = self.doc_mut(doc_id);
        if let Some(pid) = event["pid"].as_u64() {
            doc.pid = pid as u32;
        }
        if let Some(path) = event["path"].as_str() {
            doc.path = path.to_string();
        }
        match name {
            "DOCUMENT_READY" => {
                doc.ready_seq.get_or_insert(seq);
            }
            "DOCUMENT_CLOSED" => {
                doc.closed_seq.get_or_insert(seq);
                // Подія могла прийти після висновку «закрито» за списком — тоді вона уточнює шлях.
                if let Some(path) = event["final_path"].as_str() {
                    doc.final_path = Some(path.to_string());
                }
            }
            "DOCUMENT_OPEN_FAILED" => {
                let reason = event["reason"].as_str().unwrap_or("невідома причина");
                doc.failed = Some((seq, reason.to_string()));
            }
            _ => {}
        }
    }

    /// Звіряє журнал із відповіддю `GET_OPEN_DOCUMENTS`: поки зв'язку не було, події губилися.
    /// `asked_at` — номер події на момент запиту: документи, що стали готовими пізніше, у списку
    /// ще могли не з'явитися, тож їхня відсутність нічого не означає.
    pub fn apply_snapshot(&mut self, documents: &[Value], asked_at: u64) {
        let mut open_ids = HashSet::new();
        for item in documents {
            let Some(doc_id) = item["doc_id"].as_str() else {
                continue;
            };
            open_ids.insert(doc_id.to_string());
            let seq = self.next_seq();
            let doc = self.doc_mut(doc_id);
            if doc.closed_seq.is_some() {
                continue;
            }
            doc.ready_seq.get_or_insert(seq);
            if let Some(pid) = item["pid"].as_u64() {
                doc.pid = pid as u32;
            }
            if let Some(path) = item["path"].as_str() {
                doc.path = path.to_string();
            }
        }
        self.close_missing(|doc| {
            !open_ids.contains(&doc.doc_id) && doc.ready_seq.is_some_and(|s| s <= asked_at)
        });
    }

    /// Програма зникла: усе, що було відкрито, вже закрито.
    fn close_all(&mut self) {
        self.close_missing(|_| true);
    }

    fn close_missing(&mut self, is_missing: impl Fn(&DocRecord) -> bool) {
        for i in 0..self.docs.len() {
            let doc = &self.docs[i];
            if doc.closed_seq.is_none() && doc.failed.is_none() && is_missing(doc) {
                let seq = self.next_seq();
                self.docs[i].closed_seq = Some(seq);
            }
        }
    }

    // --- Прив'язка документів до кроків сценарію ---

    /// Новий цикл сценарію: усе, що сталося до нього, його не стосується.
    pub fn begin_cycle(&mut self) {
        self.forget_tracked();
        self.block_start = self.seq;
    }

    /// Сценарій почав звичайну дію (клік, клавіша...). Перша дія після очікування або точки перевірки
    /// відкриває новий блок: кроки очікування зважають лише на події від його початку. Так документ,
    /// який людина відкривала раніше, не сплутати з тим, що відкрив сценарій.
    pub fn begin_action(&mut self) {
        if !self.in_block {
            self.block_start = self.seq;
            self.in_block = true;
        }
    }

    /// Сценарій дійшов до точки перевірки або очікування: наступна дія почне новий блок.
    pub fn end_block(&mut self) {
        self.in_block = false;
    }

    /// Новий цикл або стрибок на інший крок: раніше відкриті документи більше не «наші».
    pub fn forget_tracked(&mut self) {
        self.tracked.clear();
        self.in_block = false;
    }

    /// Документ, який відкрився в поточному блоці, якщо такий уже є.
    pub fn take_opened(&mut self) -> Option<DocRecord> {
        let doc = self
            .docs
            .iter()
            .filter(|d| !self.opened_taken.contains(&d.doc_id))
            .filter(|d| d.ready_seq.is_some_and(|s| s > self.block_start))
            .min_by_key(|d| d.ready_seq)?
            .clone();
        self.opened_taken.insert(doc.doc_id.clone());
        self.tracked.push(doc.doc_id.clone());
        Some(doc)
    }

    /// Закритий документ: той, відкриття якого чекали останнім, а якщо такого не було —
    /// будь-який, закритий у поточному блоці.
    pub fn take_closed(&mut self) -> Option<DocRecord> {
        let doc = match self.tracked.last() {
            Some(id) => self
                .docs
                .iter()
                .find(|d| &d.doc_id == id && d.closed_seq.is_some())?
                .clone(),
            None => self
                .docs
                .iter()
                .filter(|d| !self.closed_taken.contains(&d.doc_id))
                .filter(|d| d.closed_seq.is_some_and(|s| s > self.block_start))
                .min_by_key(|d| d.closed_seq)?
                .clone(),
        };
        self.tracked.retain(|id| id != &doc.doc_id);
        self.closed_taken.insert(doc.doc_id.clone());
        Some(doc)
    }

    /// Остання невдала спроба відкрити документ у поточному блоці: пояснення для людини.
    pub fn open_problem(&self) -> Option<String> {
        self.docs
            .iter()
            .filter_map(|d| {
                if let Some((seq, reason)) = &d.failed {
                    let text = match reason.as_str() {
                        "cancelled" => "відкриття скасовано",
                        "cannot_open" => "файл не вдалося відкрити",
                        "unsupported_type" => "непідтримуваний тип файлу",
                        other => other,
                    };
                    return Some((*seq, format!("«{}»: {}", d.file_name(), text)));
                }
                // Наприклад, А6, який надруковано без показу на екрані.
                match (d.ready_seq, d.closed_seq) {
                    (None, Some(seq)) => {
                        Some((seq, format!("«{}» закрито без показу на екрані", d.file_name())))
                    }
                    _ => None,
                }
            })
            .filter(|(seq, _)| *seq > self.block_start)
            .max_by_key(|(seq, _)| *seq)
            .map(|(_, text)| text)
    }

    /// Назва документа, закриття якого чекає крок (якщо він уже відомий).
    pub fn awaited_name(&self) -> Option<String> {
        let id = self.tracked.last()?;
        self.docs
            .iter()
            .find(|d| &d.doc_id == id)
            .map(DocRecord::file_name)
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    fn has_reader_pid(&self, pid: u32) -> bool {
        self.docs.iter().any(|d| d.pid == pid)
    }
}

struct Shared {
    journal: Mutex<PdfJournal>,
    changed: Condvar,
    stop: AtomicBool,
    first_sync_done: AtomicBool,
}

/// Фонове з'єднання з каналом. Живе, доки триває виконання сценарію, і зупиняється в `Drop`.
pub struct PdfMonitor {
    shared: Arc<Shared>,
}

impl PdfMonitor {
    pub fn start(pipe_name: &str) -> Self {
        let shared = Arc::new(Shared {
            journal: Mutex::new(PdfJournal::default()),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
            first_sync_done: AtomicBool::new(false),
        });
        let address = format!(r"\\.\pipe\{}", pipe_name);
        let worker = Arc::clone(&shared);
        thread::spawn(move || listen_loop(&worker, &address));

        // Документи, відкриті ще до старту сценарію, мають потрапити в журнал раніше за першу дію.
        let deadline = Instant::now() + COMMAND_TIMEOUT;
        while !shared.first_sync_done.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        Self { shared }
    }

    pub fn with_journal<R>(&self, f: impl FnOnce(&mut PdfJournal) -> R) -> R {
        f(&mut self.shared.journal.lock())
    }

    /// Чекає на зміну журналу, але не довше за `timeout`, і виконує `check`.
    pub fn wait_and_check<R>(
        &self,
        timeout: Duration,
        mut check: impl FnMut(&mut PdfJournal) -> Option<R>,
    ) -> Option<R> {
        let mut journal = self.shared.journal.lock();
        if let Some(found) = check(&mut journal) {
            return Some(found);
        }
        self.shared.changed.wait_for(&mut journal, timeout);
        check(&mut journal)
    }

    /// Чи належить активне зараз вікно «PDF Майстерні».
    pub fn is_reader_foreground(&self) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId,
        };
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid));
        }
        pid != 0 && self.shared.journal.lock().has_reader_pid(pid)
    }
}

impl Drop for PdfMonitor {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
    }
}

fn open_pipe(address: &str) -> Option<File> {
    OpenOptions::new().read(true).write(true).open(address).ok()
}

/// Читає доступні байти, не блокуючись. `Err` — з'єднання обірвалося.
fn read_available(pipe: &mut File, buffer: &mut Vec<u8>) -> std::io::Result<bool> {
    let mut available = 0u32;
    unsafe {
        PeekNamedPipe(
            HANDLE(pipe.as_raw_handle()),
            None,
            0,
            None,
            Some(&mut available),
            None,
        )
    }
    .map_err(|e| std::io::Error::other(e.message()))?;
    if available == 0 {
        return Ok(false);
    }
    let start = buffer.len();
    buffer.resize(start + available as usize, 0);
    let read = pipe.read(&mut buffer[start..])?;
    buffer.truncate(start + read);
    if read == 0 {
        return Err(std::io::ErrorKind::BrokenPipe.into());
    }
    Ok(true)
}

/// Забирає з буфера завершені рядки JSON; незавершений залишок чекає на наступне читання.
fn drain_lines(buffer: &mut Vec<u8>) -> Vec<Value> {
    let Some(end) = buffer.iter().rposition(|&b| b == b'\n') else {
        return Vec::new();
    };
    let complete: Vec<u8> = buffer.drain(..=end).collect();
    complete
        .split(|&b| b == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect()
}

/// Одна команда в окремому з'єднанні (через те саме не можна водночас читати події й писати).
fn send_command(address: &str, command: &Value, stop: &AtomicBool) -> Option<Value> {
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    let expired = || stop.load(Ordering::SeqCst) || Instant::now() > deadline;

    let mut pipe = loop {
        match open_pipe(address) {
            Some(pipe) => break pipe,
            None if expired() => return None,
            None => thread::sleep(RECONNECT_INTERVAL),
        }
    };
    pipe.write_all(format!("{}\n", command).as_bytes()).ok()?;

    let mut buffer = Vec::new();
    loop {
        if read_available(&mut pipe, &mut buffer).ok()? {
            // Решта рядків у цьому з'єднанні — події, їх читає основне.
            if let Some(reply) = drain_lines(&mut buffer)
                .into_iter()
                .find(|m| m.get("reply").is_some())
            {
                return (reply["ok"] == true).then_some(reply);
            }
        } else if expired() {
            return None;
        } else {
            thread::sleep(POLL_INTERVAL);
        }
    }
}

fn listen_loop(shared: &Arc<Shared>, address: &str) {
    let mut lost_at: Option<Instant> = None;
    while !shared.stop.load(Ordering::SeqCst) {
        let Some(mut pipe) = open_pipe(address) else {
            // Програму ще не запущено — це не помилка: її відкриє крок сценарію.
            shared.first_sync_done.store(true, Ordering::SeqCst);
            if lost_at.is_some_and(|t| t.elapsed() > GONE_AFTER) {
                shared.journal.lock().close_all();
                shared.changed.notify_all();
                lost_at = None;
            }
            thread::sleep(RECONNECT_INTERVAL);
            continue;
        };

        shared.journal.lock().connected = true;
        serve_connection(shared, address, &mut pipe);
        shared.journal.lock().connected = false;
        shared.changed.notify_all();
        lost_at.get_or_insert_with(Instant::now);
        thread::sleep(POLL_INTERVAL);
    }
}

/// Читає події, доки з'єднання живе. Звірка зі списком документів іде в окремому потоці,
/// щоб читання подій не зупинялося, поки програма готує відповідь.
fn serve_connection(shared: &Arc<Shared>, address: &str, pipe: &mut File) {
    let mut buffer = Vec::new();
    let syncing = Arc::new(AtomicBool::new(false));
    let mut last_sync: Option<Instant> = None;

    while !shared.stop.load(Ordering::SeqCst) {
        match read_available(pipe, &mut buffer) {
            Err(_) => return,
            Ok(true) => {
                let mut journal = shared.journal.lock();
                for message in drain_lines(&mut buffer) {
                    journal.apply_event(&message);
                }
                drop(journal);
                shared.changed.notify_all();
            }
            Ok(false) => thread::sleep(POLL_INTERVAL),
        }

        let sync_due = last_sync.map_or(true, |t| t.elapsed() > RESYNC_INTERVAL);
        if sync_due && !syncing.swap(true, Ordering::SeqCst) {
            last_sync = Some(Instant::now());
            let shared = Arc::clone(shared);
            let syncing = Arc::clone(&syncing);
            let address = address.to_string();
            thread::spawn(move || {
                let asked_at = shared.journal.lock().seq;
                let reply = send_command(&address, &json!({"cmd": "GET_OPEN_DOCUMENTS"}), &shared.stop);
                if let Some(documents) = reply.as_ref().and_then(|r| r["documents"].as_array()) {
                    // Подія DOCUMENT_CLOSED (з final_path) може бути вже в дорозі — даємо їй випередити список.
                    thread::sleep(Duration::from_millis(100));
                    shared.journal.lock().apply_snapshot(documents, asked_at);
                    shared.changed.notify_all();
                }
                shared.first_sync_done.store(true, Ordering::SeqCst);
                syncing.store(false, Ordering::SeqCst);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(name: &str, id: &str) -> Value {
        json!({"event": name, "doc_id": id, "pid": 7, "path": format!(r"C:\Docs\{id}.pdf")})
    }

    fn closed(id: &str) -> Value {
        let mut e = event("DOCUMENT_CLOSED", id);
        e["final_path"] = json!(format!(r"D:\Saved\{id}.pdf"));
        e
    }

    fn open_docs(ids: &[&str]) -> Vec<Value> {
        ids.iter()
            .map(|id| json!({"doc_id": id, "path": format!(r"C:\Docs\{id}.pdf"), "pid": 7}))
            .collect()
    }

    fn started() -> PdfJournal {
        let mut j = PdfJournal::default();
        j.begin_cycle();
        j
    }

    #[test]
    fn ready_before_wait_step_is_not_missed() {
        let mut j = started();
        j.begin_action();
        j.apply_event(&event("DOCUMENT_OPENING", "a"));
        j.apply_event(&event("DOCUMENT_READY", "a"));
        j.begin_action(); // ще одна клавіша між Enter і кроком очікування
        j.end_block();
        assert_eq!(j.take_opened().unwrap().doc_id, "a");
        assert!(j.take_opened().is_none(), "той самий документ не можна дочекатися двічі");
        assert!(j.take_closed().is_none());
        j.apply_event(&closed("a"));
        assert_eq!(j.take_closed().unwrap().final_path.unwrap(), r"D:\Saved\a.pdf");
    }

    #[test]
    fn documents_opened_earlier_are_ignored() {
        let mut j = PdfJournal::default();
        j.apply_snapshot(&open_docs(&["before_start"]), 0);
        j.begin_cycle();
        assert!(j.take_opened().is_none());
        j.end_block(); // точка перевірки: людина сама відкрила документ
        j.apply_event(&event("DOCUMENT_READY", "by_hand"));
        j.begin_action();
        assert!(j.take_opened().is_none());
        j.apply_event(&event("DOCUMENT_READY", "mine"));
        assert_eq!(j.take_opened().unwrap().doc_id, "mine");
        j.apply_event(&closed("by_hand"));
        assert!(j.take_closed().is_none(), "чекаємо на свій документ, а не на чужий");
    }

    #[test]
    fn close_wait_works_without_open_wait() {
        let mut j = PdfJournal::default();
        j.apply_snapshot(&open_docs(&["a"]), 0);
        j.begin_cycle();
        j.begin_action(); // Alt+F4
        j.apply_event(&closed("a"));
        j.end_block();
        assert_eq!(j.take_closed().unwrap().doc_id, "a");
        assert!(j.take_closed().is_none());
    }

    #[test]
    fn lost_close_event_is_restored_from_snapshot() {
        let mut j = started();
        j.apply_event(&event("DOCUMENT_READY", "a"));
        j.take_opened().unwrap();
        let asked_at = j.seq;
        j.apply_event(&event("DOCUMENT_READY", "newer"));
        j.apply_snapshot(&[], asked_at);
        assert!(j.take_closed().unwrap().final_path.is_none());
        let newer = j.docs.iter().find(|d| d.doc_id == "newer").unwrap();
        assert!(newer.closed_seq.is_none(), "список старіший за цей документ");
    }

    #[test]
    fn program_exit_closes_documents() {
        let mut j = started();
        j.apply_event(&event("DOCUMENT_READY", "a"));
        j.take_opened().unwrap();
        j.close_all();
        assert!(j.take_closed().is_some());
    }

    #[test]
    fn failed_and_hidden_documents_are_reported_not_accepted() {
        let mut j = started();
        let mut failed = event("DOCUMENT_OPEN_FAILED", "a");
        failed["reason"] = json!("cancelled");
        j.apply_event(&failed);
        assert!(j.take_opened().is_none());
        assert_eq!(j.open_problem().unwrap(), "«a.pdf»: відкриття скасовано");
        j.apply_event(&closed("a6"));
        assert!(j.take_opened().is_none());
        assert!(j.open_problem().unwrap().contains("без показу"));
        assert_eq!(j.take_closed().unwrap().doc_id, "a6");
    }

    #[test]
    fn partial_lines_wait_for_the_rest() {
        let mut buffer = b"{\"event\":\"A\"}\n{\"eve".to_vec();
        assert_eq!(drain_lines(&mut buffer).len(), 1);
        buffer.extend_from_slice(b"nt\":\"B\"}\n");
        assert_eq!(drain_lines(&mut buffer)[0]["event"], "B");
        assert!(buffer.is_empty());
    }
}
