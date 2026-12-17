//! What the game crashed on, in its log.
//!
//! A log that ends without "The game is closing" ended in a crash or a kill, and nothing said
//! which, or where (a game Steam or Ubisoft Connect starts doesn't even give the launcher its
//! exit code). A vectored exception handler writes the first few serious exceptions (an access
//! violation, an illegal instruction, a division by zero, a stack overflow) to the log: the code,
//! where it happened (module and offset) and the code addresses found on the stack. It's called
//! before the game's own handlers, so an exception the game goes on to handle is written too,
//! said as much, and at most [`MAX_WRITTEN`] a run.
//!
//! A crashing game may hold the heap's lock or the loader lock, and tracing may be what crashed,
//! so the handler allocates nothing and waits on nothing: it formats into a buffer on its stack
//! and appends to the file with `CreateFileW`/`WriteFile`, the file's name worked out at start.
//! Modules are named from their own export directory in memory, found with `VirtualQuery`.
//!
//! Since 0.5.0 two more lines follow each: the registers, the code bytes at the crash and
//! what each register points to (`Crash registers:`), so a null or freed pointer shows at once;
//! and the callers found by following the saved frame pointers, with what the game was doing
//! (`Crash callers:`). A last-chance filter writes `The game is closing on an unhandled
//! exception` when nothing handled it. When the game crashes itself on purpose (its memory
//! allocator found a damaged block: `mov dword [0], 1`), two more lines say what is above the
//! allocator's own frames: `Crash deeper stack:` and `Crash thread:` (its id and start routine). When the game starts again, `crash_report` sends the
//! previous run's crashes to the server (`hooks_config::crash_log` reads them).

use std::ffi::c_void;
use std::fmt::Write as _;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;

/// The most exceptions written in one run.
const MAX_WRITTEN: u32 = 3;
/// The most code addresses listed from the stack, and how far up it they're looked for.
const MAX_FRAMES: usize = 10;
/// When the game crashed itself on purpose ([`deliberate`]), its allocator's own frames fill
/// the first ten: a line of this many more follows (a line holds 1,024 bytes), so the code
/// that damaged the heap shows above them.
const MORE_FRAMES_DELIBERATE: usize = 22;
const STACK_WORDS: usize = 1024;

const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
const ACCESS_VIOLATION: u32 = 0xC000_0005;
const STACK_OVERFLOW: u32 = 0xC000_00FD;

const MEM_COMMIT: u32 = 0x1000;
const MEM_IMAGE: u32 = 0x0100_0000;
const PAGE_NOACCESS: u32 = 0x01;
const PAGE_GUARD: u32 = 0x100;
const PAGE_EXECUTE_ANY: u32 = 0x10 | 0x20 | 0x40 | 0x80;

const FILE_APPEND_DATA: u32 = 0x4;
const FILE_SHARE_READ_WRITE: u32 = 0x1 | 0x2;
const OPEN_EXISTING: u32 = 3;
const INVALID_HANDLE: isize = -1;

#[repr(C)]
struct ExceptionRecord {
    code: u32,
    flags: u32,
    record: *mut ExceptionRecord,
    address: *mut c_void,
    parameters: u32,
    information: [usize; 15],
}

#[repr(C)]
struct ExceptionPointers {
    record: *mut ExceptionRecord,
    /// The x86 `CONTEXT`; only `Eip` and `Esp` are read, by their offsets.
    context: *const u8,
}

// The x86 `CONTEXT`'s integer and control registers, by offset.
const CONTEXT_EDI: usize = 0x9C;
const CONTEXT_ESI: usize = 0xA0;
const CONTEXT_EBX: usize = 0xA4;
const CONTEXT_EDX: usize = 0xA8;
const CONTEXT_ECX: usize = 0xAC;
const CONTEXT_EAX: usize = 0xB0;
const CONTEXT_EBP: usize = 0xB4;
const CONTEXT_EIP: usize = 0xB8;
const CONTEXT_ESP: usize = 0xC4;
/// The most callers followed through the saved frame pointers, and how far above `esp` a
/// frame may be.
const MAX_CALLERS: usize = 8;
const FRAMES_WITHIN: usize = 0x10_0000;
/// The code bytes written from where it crashed.
const CODE_BYTES: usize = 16;

#[repr(C)]
#[derive(Default)]
struct MemoryInfo {
    base: usize,
    allocation_base: usize,
    allocation_protect: u32,
    size: usize,
    state: u32,
    protect: u32,
    kind: u32,
}

#[repr(C)]
#[derive(Default)]
struct SystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[link(name = "kernel32")]
extern "system" {
    fn AddVectoredExceptionHandler(first: u32, handler: unsafe extern "system" fn(*mut ExceptionPointers) -> i32) -> *mut c_void;
    fn VirtualQuery(address: *const c_void, info: *mut MemoryInfo, length: usize) -> usize;
    fn CreateFileW(name: *const u16, access: u32, share: u32, security: *const c_void, disposition: u32, flags: u32, template: isize) -> isize;
    fn WriteFile(file: isize, buffer: *const u8, length: u32, written: *mut u32, overlapped: *mut c_void) -> i32;
    fn CloseHandle(handle: isize) -> i32;
    fn GetSystemTime(time: *mut SystemTime);
    fn SetUnhandledExceptionFilter(filter: Option<unsafe extern "system" fn(*mut ExceptionPointers) -> i32>) -> Option<unsafe extern "system" fn(*mut ExceptionPointers) -> i32>;
    // As code_check.rs declares it.
    fn GetModuleHandleW(name: *const u16) -> usize;
}

/// The filter that was there before ours (the game's, or Windows' default), called after ours.
static PREVIOUS_FILTER: AtomicUsize = AtomicUsize::new(0);

/// The log's name, wide and nul-terminated.
static LOG: OnceLock<Vec<u16>> = OnceLock::new();
/// The game's executable: where it's loaded, and its file name (an executable has no export
/// directory to name it).
static EXE_BASE: AtomicUsize = AtomicUsize::new(0);
static EXE_NAME: OnceLock<String> = OnceLock::new();
static WRITTEN: AtomicU32 = AtomicU32::new(0);

/// Starts writing the game's serious exceptions to `log`. Once, at start.
pub fn install(log: &std::path::Path) {
    use std::os::windows::ffi::OsStrExt as _;
    if LOG.set(log.as_os_str().encode_wide().chain(Some(0)).collect()).is_err() {
        return;
    }
    if let Some((base, _)) = unsafe { crate::module_bounds() } {
        EXE_BASE.store(base, Ordering::Relaxed);
    }
    if let Some(name) = std::env::current_exe().ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())) {
        let _ = EXE_NAME.set(name);
    }
    // Last in the list of vectored handlers (any the game adds go first), but before the
    // game's own __try/__except: an exception it handles is still seen here.
    if unsafe { AddVectoredExceptionHandler(0, handler) }.is_null() {
        tracing::warn!("Crash details: the exception handler couldn't be added");
    }
    // The last chance: nothing handled it. The game may set its own filter later and take
    // this one's place; the next start then tells a fatal crash by the log's end instead
    // ([`check_filter`] says whether it did).
    if let Some(previous) = unsafe { SetUnhandledExceptionFilter(Some(unhandled)) } {
        PREVIOUS_FILTER.store(previous as usize, Ordering::Relaxed);
    }
    find_other_overlays();
}

/// Whether our last-chance filter is still the one in place, once Direct3D is up (the first
/// frame; 0.5.9's F10): the game, its graphics driver or another program's overlay may have put
/// its own in, and a crash nothing handles then ends the game without our line (a silent end).
/// Windows has no call that only reads it: it's set and, if it wasn't ours, the other one is put
/// back as it was.
fn check_filter() {
    let ours = unhandled as usize;
    let now = unsafe { SetUnhandledExceptionFilter(Some(unhandled)) };
    match now {
        Some(f) if f as usize == ours => tracing::info!("Crash details: our last-chance exception filter is still in place after Direct3D's start"),
        other => {
            unsafe { SetUnhandledExceptionFilter(other) };
            let mut line = Line::new();
            match other {
                Some(f) => unsafe { place(&mut line, f as usize) },
                None => line.push("none (Windows' own)"),
            }
            // Blacklist installing its own filter after Direct3D's start is normal (57 times
            // across 18 players in 16 h of 0.5.9 production telemetry): info, not a warning.
            tracing::info!(
                "Crash details: our last-chance exception filter was replaced after the game started, by {}: the game's filter is put back for now; a crash nothing handles can still end the game without our line",
                String::from_utf8_lossy(line.bytes()).trim_end()
            );
        }
    }
}

// ---------- Other overlays (0.5.9's F9) ----------

/// Other programs' overlays found loaded in the game: bit `i` is
/// `hooks_config::crash_log::OTHER_OVERLAYS[i]`. Kept once found. Read by the exception handler
/// and the freeze watch, which must not look for modules themselves (that waits on the loader).
static OTHER_OVERLAYS: AtomicU32 = AtomicU32::new(0);

/// Looks for other programs' overlays loaded in the game (by their DLLs' names), at start and at
/// our overlay's start: crash and freeze records name them. Answers those loaded now.
pub fn find_other_overlays() -> u32 {
    let mut loaded = 0u32;
    for (i, (dll, _)) in hooks_config::crash_log::OTHER_OVERLAYS.iter().enumerate() {
        let name: Vec<u16> = dll.encode_utf16().chain(Some(0)).collect();
        if unsafe { GetModuleHandleW(name.as_ptr()) } != 0 {
            loaded |= 1 << i;
        }
    }
    OTHER_OVERLAYS.fetch_or(loaded, Ordering::Relaxed);
    loaded
}

/// Writes the other overlays found (`other overlays RTSS, Discord; `), first in what the game was
/// doing (the server keeps 190 characters of it), or nothing when there are none.
fn other_overlays(line: &mut Line) {
    let loaded = OTHER_OVERLAYS.load(Ordering::Relaxed);
    if loaded == 0 {
        return;
    }
    line.push("other overlays ");
    // The 32-bit and 64-bit DLLs of one program are next to each other: its name once.
    let mut last = "";
    for (i, (_, short)) in hooks_config::crash_log::OTHER_OVERLAYS.iter().enumerate() {
        if loaded & (1 << i) != 0 && *short != last {
            if !last.is_empty() {
                line.push(", ");
            }
            line.push(short);
            last = *short;
        }
    }
    line.push("; ");
}

/// The last-chance filter: says the game is closing on it, then hands it on.
unsafe extern "system" fn unhandled(pointers: *mut ExceptionPointers) -> i32 {
    if let Some(record) = pointers.as_ref().and_then(|p| p.record.as_ref()) {
        let mut line = Line::new();
        timestamp(&mut line);
        let _ = write!(line, " ERROR hooks::crash: The game is closing on an unhandled exception {:#010X} at ", record.code);
        place(&mut line, record.address as usize);
        append(line.bytes());
    }
    match PREVIOUS_FILTER.load(Ordering::Relaxed) {
        0 => EXCEPTION_CONTINUE_SEARCH,
        f => {
            let previous: unsafe extern "system" fn(*mut ExceptionPointers) -> i32 = std::mem::transmute(f);
            previous(pointers)
        }
    }
}

fn what(code: u32) -> Option<&'static str> {
    Some(match code {
        ACCESS_VIOLATION => "access violation",
        0xC000_001D => "illegal instruction",
        0xC000_0096 => "privileged instruction",
        0xC000_0094 => "integer division by zero",
        0xC000_0095 => "integer overflow",
        STACK_OVERFLOW => "stack overflow",
        0xC000_0006 => "in-page error",
        0xC000_0374 => "heap corruption",
        0xC000_008C => "array bounds exceeded",
        _ => return None,
    })
}

/// The first exception of a run that [`what`] doesn't list was written (0.5.9's F10).
static UNLISTED_WRITTEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The first exception of a run whose code [`what`] doesn't list, a warning or an error
/// (`hooks_config::crash_log::unlisted_worth_a_line`), written once: an exception the game
/// handles, or one that ends it which the list misses. Not in the words of an exception's line:
/// the crash log's reader doesn't take it for a crash.
unsafe fn unlisted(record: &ExceptionRecord) {
    if UNLISTED_WRITTEN.load(Ordering::Relaxed) || !hooks_config::crash_log::unlisted_worth_a_line(record.code) || UNLISTED_WRITTEN.swap(true, Ordering::Relaxed) {
        return;
    }
    let mut line = Line::new();
    timestamp(&mut line);
    let _ = write!(line, " WARN hooks::crash: An exception of a kind not on the crash list: {:#010X} at ", record.code);
    place(&mut line, record.address as usize);
    line.push(" (only the run's first such one is written)");
    append(line.bytes());
}

unsafe extern "system" fn handler(pointers: *mut ExceptionPointers) -> i32 {
    let Some(pointers) = pointers.as_ref() else { return EXCEPTION_CONTINUE_SEARCH };
    let Some(record) = pointers.record.as_ref() else { return EXCEPTION_CONTINUE_SEARCH };
    let Some(name) = what(record.code) else {
        unlisted(record);
        return EXCEPTION_CONTINUE_SEARCH;
    };
    if WRITTEN.fetch_add(1, Ordering::Relaxed) >= MAX_WRITTEN {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let mut line = Line::new();
    timestamp(&mut line);
    let _ = write!(line, " ERROR hooks::crash: The game hit an exception: {:#010X} {name}", record.code);
    if record.code == ACCESS_VIOLATION && record.parameters >= 2 {
        let how = match record.information[0] {
            0 => "reading",
            1 => "writing",
            _ => "executing",
        };
        let _ = write!(line, " ({how} {:#010x})", record.information[1]);
    }
    line.push(" at ");
    place(&mut line, record.address as usize);
    // A stack overflow leaves this handler little stack: no walk then.
    if record.code != STACK_OVERFLOW && !pointers.context.is_null() {
        let esp = std::ptr::read_unaligned(pointers.context.add(CONTEXT_ESP).cast::<u32>()) as usize;
        let eip = std::ptr::read_unaligned(pointers.context.add(CONTEXT_EIP).cast::<u32>()) as usize;
        if eip != record.address as usize {
            line.push(" (eip ");
            place(&mut line, eip);
            line.push(")");
        }
        line.push(". On the stack:");
        stack(&mut line, esp, 0, MAX_FRAMES);
    }
    line.push(". If the game handles it, it carries on.\n");
    append(line.bytes());
    if record.code != STACK_OVERFLOW && !pointers.context.is_null() {
        details(pointers.context);
    }
    EXCEPTION_CONTINUE_SEARCH
}

/// The two lines after an exception's: its registers, the code there and what the registers
/// point to; then its callers by frame pointers and what the game was doing.
unsafe fn details(context: *const u8) {
    let reg = |at: usize| std::ptr::read_unaligned(context.add(at).cast::<u32>()) as usize;
    let regs = [
        ("eax", reg(CONTEXT_EAX)),
        ("ebx", reg(CONTEXT_EBX)),
        ("ecx", reg(CONTEXT_ECX)),
        ("edx", reg(CONTEXT_EDX)),
        ("esi", reg(CONTEXT_ESI)),
        ("edi", reg(CONTEXT_EDI)),
    ];
    let (ebp, esp, eip) = (reg(CONTEXT_EBP), reg(CONTEXT_ESP), reg(CONTEXT_EIP));
    let mut line = Line::new();
    timestamp(&mut line);
    line.push(" ERROR hooks::crash: Crash registers:");
    for (name, value) in regs {
        let _ = write!(line, " {name}={value:08x}");
    }
    let _ = write!(line, " ebp={ebp:08x} esp={esp:08x}; code at eip:");
    if readable(eip, CODE_BYTES) {
        for i in 0..CODE_BYTES {
            let _ = write!(line, " {:02x}", *((eip + i) as *const u8));
        }
    } else {
        line.push(" unreadable");
    }
    line.push("; pointing to:");
    let mut any = false;
    for (name, value) in regs {
        if value > 0x10000 && value % 4 == 0 && readable(value, 4) {
            let _ = write!(line, "{} {name}->{:08x}", if any { "," } else { "" }, std::ptr::read_unaligned(value as *const u32));
            any = true;
        }
    }
    if !any {
        line.push(" nothing readable");
    }
    append(line.bytes());

    let mut line = Line::new();
    timestamp(&mut line);
    line.push(" ERROR hooks::crash: Crash callers:");
    if callers(&mut line, ebp, esp) == 0 {
        line.push(" none by frame pointers");
    }
    line.push("; the game was: ");
    doing(&mut line);
    append(line.bytes());

    if deliberate(eip) {
        let mut line = Line::new();
        timestamp(&mut line);
        line.push(" ERROR hooks::crash: Crash deeper stack:");
        stack(&mut line, esp, MAX_FRAMES, MORE_FRAMES_DELIBERATE);
        append(line.bytes());

        let mut line = Line::new();
        timestamp(&mut line);
        let _ = write!(line, " ERROR hooks::crash: Crash thread: thread {} started at ", GetCurrentThreadId());
        match thread_start() {
            Some(start) => place(&mut line, start),
            None => line.push("an unknown place"),
        }
        line.push("; the game crashed itself on purpose (its memory allocator found a damaged block)");
        append(line.bytes());
    }
}

/// True when the code at `eip` is the game's own deliberate crash, `mov dword [0], 1`: its
/// memory allocator's check that a block's header is sound failed, so the damage was done
/// earlier by other code and the stack's first frames are only the allocator's.
unsafe fn deliberate(eip: usize) -> bool {
    const CRASH_ON_PURPOSE: [u8; 10] = [0xc7, 0x05, 0, 0, 0, 0, 1, 0, 0, 0];
    readable(eip, CRASH_ON_PURPOSE.len()) && std::slice::from_raw_parts(eip as *const u8, CRASH_ON_PURPOSE.len()) == CRASH_ON_PURPOSE
}

/// Where the crashing thread's own start routine is (what `CreateThread` was given).
unsafe fn thread_start() -> Option<usize> {
    const THREAD_QUERY_SET_WIN32_START_ADDRESS: u32 = 9;
    const CURRENT_THREAD: isize = -2;
    let mut start = 0usize;
    let status = NtQueryInformationThread(
        CURRENT_THREAD,
        THREAD_QUERY_SET_WIN32_START_ADDRESS,
        (&mut start as *mut usize).cast(),
        std::mem::size_of::<usize>() as u32,
        std::ptr::null_mut(),
    );
    (status >= 0 && start != 0).then_some(start)
}

#[link(name = "ntdll")]
extern "system" {
    fn NtQueryInformationThread(thread: isize, class: u32, info: *mut c_void, length: u32, returned: *mut u32) -> i32;
}

/// The callers found by following the saved frame pointers from `ebp`: each frame's return
/// address, while frames go up the stack and return into code.
unsafe fn callers(line: &mut Line, mut ebp: usize, esp: usize) -> usize {
    let mut found = 0;
    let mut below = esp;
    while found < MAX_CALLERS {
        if ebp < below || ebp > esp.saturating_add(FRAMES_WITHIN) || ebp % 4 != 0 || !readable(ebp, 8) {
            break;
        }
        let next = std::ptr::read_unaligned(ebp as *const u32) as usize;
        let ret = std::ptr::read_unaligned((ebp + 4) as *const u32) as usize;
        if !is_code(ret) {
            break;
        }
        line.push(if found == 0 { " " } else { ", " });
        place(line, ret);
        found += 1;
        if next <= ebp {
            break;
        }
        below = ebp + 8;
        ebp = next;
    }
    found
}

// ---------- What the game was doing ----------
//
// Read by the handler, which may not allocate nor wait: kept as bytes in a fixed buffer,
// written every couple of seconds by the freeze watch's thread ([`refresh_doing`]).

const DOING_MAX: usize = 140;
static DOING: [std::sync::atomic::AtomicU8; DOING_MAX] = [const { std::sync::atomic::AtomicU8::new(0) }; DOING_MAX];
static DOING_LEN: AtomicUsize = AtomicUsize::new(0);
/// The last save (milliseconds since [`START`]; 0: none yet).
static LAST_SAVE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The game saved (a checkpoint, or a mission's end): crashes say how long before.
pub fn saved() {
    LAST_SAVE.store(since_start().max(1), Ordering::Relaxed);
}

/// What the game is doing now, as the handler writes it.
fn refresh_doing() {
    let text = crate::game_state::summary();
    let mut n = text.len().min(DOING_MAX);
    while !text.is_char_boundary(n) {
        n -= 1;
    }
    DOING_LEN.store(0, Ordering::Relaxed);
    for (slot, b) in DOING.iter().zip(&text.as_bytes()[..n]) {
        slot.store(*b, Ordering::Relaxed);
    }
    DOING_LEN.store(n, Ordering::Release);
}

/// Writes what the game was doing, how long after its start and its last save; first, the other
/// programs' overlays in it ([`other_overlays`]).
fn doing(line: &mut Line) {
    other_overlays(line);
    let n = DOING_LEN.load(Ordering::Acquire).min(DOING_MAX);
    let mut bytes = [0u8; DOING_MAX];
    for (b, slot) in bytes.iter_mut().zip(&DOING[..n]) {
        *b = slot.load(Ordering::Relaxed);
    }
    if n == 0 {
        line.push("unknown");
    } else {
        line.push_bytes(&bytes[..n]);
    }
    let now = since_start();
    let _ = write!(line, ", {} s after start", now / 1000);
    match LAST_SAVE.load(Ordering::Relaxed) {
        0 => line.push(", no save yet"),
        at => {
            let _ = write!(line, ", saved {} s before", now.saturating_sub(at) / 1000);
        }
    }
}

/// `module+0xoffset`, or the bare address outside any module.
unsafe fn place(line: &mut Line, address: usize) {
    match module_of(address) {
        Some(base) => {
            module_name(line, base);
            let _ = write!(line, "+{:#x}", address - base);
        }
        None => {
            let _ = write!(line, "{address:#010x}");
        }
    }
}

/// The code addresses found in the stack's words above `esp`: return addresses, mostly.
unsafe fn stack(line: &mut Line, esp: usize, skip: usize, most: usize) {
    // `skip` code addresses are passed over (the ones a line before has), then up to `most` listed.
    let mut seen = 0;
    let mut found = 0;
    let mut page_end = 0;
    for i in 0..STACK_WORDS {
        let Some(at) = esp.checked_add(i * 4) else { break };
        let Some(at_end) = at.checked_add(4) else { break };
        if at_end > page_end {
            let Some(end) = readable_until(at) else { break };
            page_end = end;
        }
        if at_end > page_end {
            break;
        }
        let value = std::ptr::read_unaligned(at as *const u32) as usize;
        if is_code(value) {
            seen += 1;
            if seen <= skip {
                continue;
            }
            line.push(if found == 0 { " " } else { ", " });
            place(line, value);
            found += 1;
            if found == most {
                break;
            }
        }
    }
    if found == 0 {
        line.push(" nothing readable");
    }
}

unsafe fn query(address: usize) -> Option<MemoryInfo> {
    let mut info = MemoryInfo::default();
    (VirtualQuery(address as *const c_void, &mut info, std::mem::size_of::<MemoryInfo>()) != 0).then_some(info)
}

/// Where the readable memory that `address` is in ends.
unsafe fn readable_until(address: usize) -> Option<usize> {
    let info = query(address)?;
    (info.state == MEM_COMMIT && info.protect & (PAGE_NOACCESS | PAGE_GUARD) == 0 && info.protect != 0).then(|| info.base + info.size)
}

/// Whether `length` bytes at `address` are committed and readable, across as many regions as
/// they take (a buffer that runs on into the next allocation is readable: the ragdoll fix took
/// such lists for freed ones, 0.5.6).
pub(crate) unsafe fn readable(address: usize, length: usize) -> bool {
    let Some(last) = address.checked_add(length) else { return false };
    let mut at = address;
    while at < last {
        match readable_until(at) {
            Some(end) if end > at => at = end,
            _ => return false,
        }
    }
    readable_until(address).is_some()
}

/// Whether `length` bytes at `address` are committed and writable (read-write or copy-on-write,
/// not guarded), across as many regions as they take.
pub(crate) unsafe fn writable(address: usize, length: usize) -> bool {
    const PAGE_WRITABLE: u32 = 0x04 | 0x08 | 0x40 | 0x80;
    let Some(last) = address.checked_add(length) else { return false };
    if length == 0 {
        return false;
    }
    let mut at = address;
    while at < last {
        match query(at) {
            Some(info) if info.state == MEM_COMMIT && info.protect & (PAGE_NOACCESS | PAGE_GUARD) == 0 && info.protect & PAGE_WRITABLE != 0 && info.base + info.size > at => {
                at = info.base + info.size;
            }
            _ => return false,
        }
    }
    true
}

unsafe fn is_code(address: usize) -> bool {
    address > 0x10000 && query(address).is_some_and(|i| i.state == MEM_COMMIT && i.kind == MEM_IMAGE && i.protect & PAGE_EXECUTE_ANY != 0)
}

/// The base of the module (`.exe` or `.dll`) that `address` is in.
unsafe fn module_of(address: usize) -> Option<usize> {
    query(address).filter(|i| i.kind == MEM_IMAGE && i.allocation_base != 0).map(|i| i.allocation_base)
}

/// The module's name: the executable's file name, or the name in a DLL's export directory.
unsafe fn module_name(line: &mut Line, base: usize) {
    if base == EXE_BASE.load(Ordering::Relaxed) {
        if let Some(name) = EXE_NAME.get() {
            line.push(name);
            return;
        }
    }
    if let Some(name) = export_name(base) {
        line.push_bytes(name);
    } else {
        let _ = write!(line, "{base:#010x}");
    }
}

/// The name in a PE32 image's export directory, read from memory.
unsafe fn export_name(base: usize) -> Option<&'static [u8]> {
    let read_u32 = |at: usize| readable(at, 4).then(|| std::ptr::read_unaligned(at as *const u32) as usize);
    let nt = base + read_u32(base + 0x3c)?;
    // The PE32 optional header's first data directory (exports) is 96 bytes into it.
    let exports = read_u32(nt + 24 + 96)?;
    if exports == 0 {
        return None;
    }
    let name = base + read_u32(base + exports + 12)?;
    let mut length = 0;
    while length < 64 && readable(name + length, 1) && *((name + length) as *const u8) != 0 {
        length += 1;
    }
    let name = std::slice::from_raw_parts(name as *const u8, length);
    // Only what a module's name has: another byte (a damaged or odd image) would be written
    // into the log raw, and the log's reader takes a line for text.
    (length > 0 && name.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))).then_some(name)
}

/// The time as the log's other lines have it (`2026-10-16T19:43:27.038000Z`).
unsafe fn timestamp(line: &mut Line) {
    let mut t = SystemTime::default();
    GetSystemTime(&mut t);
    let _ = write!(
        line,
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}000Z",
        t.year, t.month, t.day, t.hour, t.minute, t.second, t.milliseconds
    );
}

unsafe fn append(bytes: &[u8]) {
    let Some(name) = LOG.get() else { return };
    let file = CreateFileW(name.as_ptr(), FILE_APPEND_DATA, FILE_SHARE_READ_WRITE, std::ptr::null(), OPEN_EXISTING, 0, 0);
    if file == INVALID_HANDLE || file == 0 {
        return;
    }
    let mut written = 0;
    WriteFile(file, bytes.as_ptr(), bytes.len() as u32, &mut written, std::ptr::null_mut());
    CloseHandle(file);
}

/// A line built on the stack: what doesn't fit is cut.
struct Line {
    buffer: [u8; 1024],
    length: usize,
}

impl Line {
    fn new() -> Self {
        Self { buffer: [0; 1024], length: 0 }
    }

    fn push(&mut self, text: &str) {
        self.push_bytes(text.as_bytes());
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        // Keep room for the line's end.
        let room = self.buffer.len() - 1 - self.length;
        let n = bytes.len().min(room);
        self.buffer[self.length..self.length + n].copy_from_slice(&bytes[..n]);
        self.length += n;
    }

    fn bytes(&mut self) -> &[u8] {
        if self.buffer[..self.length].last() != Some(&b'\n') {
            self.buffer[self.length] = b'\n';
            self.length += 1;
        }
        &self.buffer[..self.length]
    }
}

impl std::fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.push(s);
        Ok(())
    }
}

// ---------- Freezes ----------
//
// A game that freezes (the picture stops, the sound plays on) throws nothing, so nothing above
// sees it (Tea_bag's three freezes, TrustInDemon's matches). Each frame the overlay draws says
// so ([`frame`]); a watchdog thread that sees none for [`FROZEN_AFTER`] while the game's
// window is in front suspends the thread that draws and the game's main thread for a moment,
// writes where each is (module and offset, and the code addresses on its stack) to the log as
// for an exception, and resumes them: once a freeze, at most [`MAX_FREEZES`] a run.

/// No frame for this long, with the game's window in front: frozen.
const FROZEN_AFTER: std::time::Duration = std::time::Duration::from_secs(10);
const MAX_FREEZES: u32 = 3;
/// How often a freeze that goes on is said to.
const STILL_FROZEN_EVERY: std::time::Duration = std::time::Duration::from_secs(30);
/// The most of them one freeze gets.
const MOST_STILL_FROZEN_LINES: u32 = 10;
/// `CONTEXT_i386 | CONTEXT_CONTROL`: EIP, ESP and the rest of the control registers.
const CONTEXT_CONTROL: u32 = 0x0001_0001;
/// `THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION`.
const THREAD_ACCESS: u32 = 0x0002 | 0x0008 | 0x0040;

/// The x86 `CONTEXT` (716 bytes); its flags first, `Eip`/`Esp` read by their offsets.
#[repr(C, align(16))]
struct ThreadContext {
    bytes: [u8; 0x2CC],
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentThreadId() -> u32;
    fn GetCurrentProcessId() -> u32;
    fn OpenThread(access: u32, inherit: i32, id: u32) -> isize;
    fn SuspendThread(thread: isize) -> u32;
    fn ResumeThread(thread: isize) -> u32;
    fn GetThreadContext(thread: isize, context: *mut ThreadContext) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, process: u32) -> isize;
    fn Thread32First(snapshot: isize, entry: *mut ThreadEntry) -> i32;
    fn Thread32Next(snapshot: isize, entry: *mut ThreadEntry) -> i32;
}

/// `THREADENTRY32`.
#[repr(C)]
struct ThreadEntry {
    size: u32,
    usage: u32,
    thread: u32,
    process: u32,
    base_priority: i32,
    delta_priority: i32,
    flags: u32,
}

/// `TH32CS_SNAPTHREAD`.
const SNAP_THREADS: u32 = 0x4;
/// The most other threads written at a freeze.
const MOST_OTHER_THREADS: usize = 64;

/// The game's threads besides `skip`, at most [`MOST_OTHER_THREADS`] (none if Windows won't say).
unsafe fn other_threads(skip: &[u32]) -> ([u32; MOST_OTHER_THREADS], usize) {
    let mut found = [0u32; MOST_OTHER_THREADS];
    let mut n = 0;
    let snapshot = CreateToolhelp32Snapshot(SNAP_THREADS, 0);
    if snapshot == -1 || snapshot == 0 {
        return (found, 0);
    }
    let me = GetCurrentProcessId();
    let mut entry = ThreadEntry {
        size: std::mem::size_of::<ThreadEntry>() as u32,
        usage: 0,
        thread: 0,
        process: 0,
        base_priority: 0,
        delta_priority: 0,
        flags: 0,
    };
    let mut more = Thread32First(snapshot, &mut entry) != 0;
    while more && n < MOST_OTHER_THREADS {
        if entry.process == me && !skip.contains(&entry.thread) {
            found[n] = entry.thread;
            n += 1;
        }
        entry.size = std::mem::size_of::<ThreadEntry>() as u32;
        more = Thread32Next(snapshot, &mut entry) != 0;
    }
    CloseHandle(snapshot);
    (found, n)
}

#[link(name = "user32")]
extern "system" {
    fn GetForegroundWindow() -> isize;
    fn GetWindowThreadProcessId(window: isize, process: *mut u32) -> u32;
    fn IsIconic(window: isize) -> i32;
    fn IsHungAppWindow(window: isize) -> i32;
    fn IsWindow(window: isize) -> i32;
}

/// The game's main thread (the one that loaded this DLL), the one that last drew a frame, and
/// when (milliseconds since [`START`]; 0: none yet).
static MAIN_THREAD: AtomicU32 = AtomicU32::new(0);
static FRAME_THREAD: AtomicU32 = AtomicU32::new(0);
static LAST_FRAME: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static START: OnceLock<std::time::Instant> = OnceLock::new();
static FREEZES: AtomicU32 = AtomicU32::new(0);

fn since_start() -> u64 {
    u64::try_from(START.get_or_init(std::time::Instant::now).elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The game drew a frame (the overlay's render, on the thread that draws).
pub fn frame() {
    FRAME_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
    if LAST_FRAME.swap(since_start().max(1), Ordering::Relaxed) == 0 {
        tracing::info!("Overlay: its first frame drawn, {} s after the game started", since_start() / 1000);
        // Direct3D is up: is our last-chance filter still the one in place?
        check_filter();
    }
}

/// The overlay is set up and should draw from now on (its first frame or the warning that
/// none came say whether it does: "F5 does nothing", Jon2214 and BlueBlueS, 2026-11).
pub fn overlay_ready() {
    OVERLAY_READY.store(true, Ordering::Relaxed);
}

static OVERLAY_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// This long with the game in front and the overlay ready but no frame: it isn't drawing.
const NO_FRAME_WARNING: std::time::Duration = std::time::Duration::from_secs(60);

/// Starts watching for freezes, from the thread that loaded this DLL (the game's main one).
pub fn watch_for_freezes() {
    MAIN_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
    since_start();
    let spawned = std::thread::Builder::new().name(String::from("freeze-watch")).spawn(|| {
        // Set when a freeze is written, cleared when frames come again.
        let mut written = false;
        // How long the game was in front with the overlay ready but no frame yet.
        let mut no_frame = std::time::Duration::ZERO;
        let mut no_frame_said = false;
        // How long the last freeze has gone on, and when it was last said to be going on.
        let mut frozen_for = std::time::Duration::ZERO;
        let mut still_said = std::time::Duration::ZERO;
        // The freeze has its lines in the log (the first MAX_FREEZES of a run do), and how many
        // "still frozen" lines it has had.
        let mut reported = false;
        let mut still_lines = 0u32;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            refresh_doing();
            // The game's window, kept while it's the one in front: once the game hangs Windows
            // puts its own ghost in front, which is when the hang has to be asked about.
            let front = in_front();
            let last = LAST_FRAME.load(Ordering::Relaxed);
            if last == 0 && OVERLAY_READY.load(Ordering::Relaxed) && !no_frame_said && front {
                no_frame += std::time::Duration::from_secs(2);
                if no_frame >= NO_FRAME_WARNING {
                    no_frame_said = true;
                    tracing::warn!(
                        "Overlay: no frame drawn in {} s with the game in front, so its key won't open it (and freezes can't be seen). Another overlay or program may be drawing on the game first: Ubisoft Connect's, Discord, Steam, MSI Afterburner/RivaTuner, NVIDIA or AMD",
                        no_frame.as_secs()
                    );
                }
            }
            let quiet = std::time::Duration::from_millis(since_start().saturating_sub(last));
            if last == 0 || quiet < FROZEN_AFTER {
                // Frames again after a freeze: it recovered (a freeze with no such line, and no
                // normal close, was the one that ended the game).
                if written && reported {
                    tracing::info!("The game's frames came back: it was frozen for {} s", frozen_for.as_secs());
                }
                written = false;
                reported = false;
                still_lines = 0;
                continue;
            }
            // In front, or marked as not responding by Windows (its window then isn't the one in
            // front, which hid hangs that lasted).
            let hung = marked_hung();
            if written {
                frozen_for = quiet;
                // Said only of a freeze that has its lines, while the window is still the one
                // in front or marked as hung (not while the player has it minimised), and not
                // for ever.
                if reported && (hung || front) && still_lines < MOST_STILL_FROZEN_LINES && quiet >= still_said + STILL_FROZEN_EVERY {
                    still_said = quiet;
                    still_lines += 1;
                    tracing::warn!("The game is still frozen: no frame for {} s{}", quiet.as_secs(), if hung { ", Windows says it's not responding" } else { "" });
                }
                continue;
            }
            if !front && !hung {
                continue;
            }
            written = true;
            frozen_for = quiet;
            still_said = quiet;
            reported = FREEZES.fetch_add(1, Ordering::Relaxed) < MAX_FREEZES;
            if !reported {
                continue;
            }
            let (main, drawing) = (MAIN_THREAD.load(Ordering::Relaxed), FRAME_THREAD.load(Ordering::Relaxed));
            unsafe {
                where_is(drawing, "the thread that draws", quiet, true);
                if main != drawing {
                    where_is(main, "the main thread", quiet, false);
                }
                // Every other thread too: a freeze is often two threads each waiting on the other,
                // or on a lock a third holds (DX9's Alt+Enter: the drawing thread waits on
                // Direct3D's lock, the main thread on the drawing thread; the Surface, 23 Nov 2026).
                let (others, n) = other_threads(&[main, drawing, GetCurrentThreadId()]);
                for &id in &others[..n] {
                    where_is(id, "", quiet, false);
                }
            }
            tracing::warn!(
                "The game froze: no frame for {} s with its window {} (where its threads were is above)",
                quiet.as_secs(),
                if hung { "marked not responding by Windows" } else { "in front" }
            );
        }
    });
    if spawned.is_err() {
        tracing::warn!("Freeze watch: its thread couldn't start");
    }
}

/// The game's window as last seen in front (0: none yet).
static GAME_WINDOW: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Whether the window in front is the game's, and not minimised: a fullscreen game that lost the
/// focus (another program's window, Alt+Tab) can be in front again but still minimised, drawing
/// nothing until it's restored, which read as a freeze (seen on a Surface, DirectX 9).
fn in_front() -> bool {
    unsafe {
        let window = GetForegroundWindow();
        let mut process = 0;
        let ours = window != 0 && GetWindowThreadProcessId(window, &mut process) != 0 && process == GetCurrentProcessId();
        if ours {
            GAME_WINDOW.store(window, Ordering::Relaxed);
        }
        ours && IsIconic(window) == 0
    }
}

/// Whether Windows has marked the game's window as not responding (it gave the window up as a
/// hang: once it did, the window in front is its ghost, another process's, so [`in_front`] no
/// longer says it's the game's), and the window isn't minimised.
fn marked_hung() -> bool {
    unsafe {
        let window = GAME_WINDOW.load(Ordering::Relaxed);
        window != 0 && IsWindow(window) != 0 && IsHungAppWindow(window) != 0 && IsIconic(window) == 0
    }
}

/// Writes where thread `id` (`which` thread; empty for one of the others) is: suspended only while its registers and stack are read (into a
/// line on this thread's stack: nothing is allocated, nor waited on, while it's held).
unsafe fn where_is(id: u32, which: &str, quiet: std::time::Duration, with_doing: bool) {
    if id == 0 {
        return;
    }
    let thread = OpenThread(THREAD_ACCESS, 0, id);
    if thread == 0 {
        return;
    }
    let mut line = Line::new();
    timestamp(&mut line);
    // Another thread (no `which`): a line of its own kind, which the crash log's reader
    // (hooks_config::crash_log) doesn't take for a freeze of its own.
    let _ = if which.is_empty() {
        write!(line, " WARN hooks::crash: At the freeze, thread {id} is at ")
    } else {
        write!(
            line,
            " ERROR hooks::crash: The game froze: no frame for {} s; {which} (thread {id}) is at ",
            quiet.as_secs()
        )
    };
    if SuspendThread(thread) != u32::MAX {
        let mut context = ThreadContext { bytes: [0; 0x2CC] };
        context.bytes[..4].copy_from_slice(&CONTEXT_CONTROL.to_le_bytes());
        if GetThreadContext(thread, &mut context) != 0 {
            let eip = std::ptr::read_unaligned(context.bytes.as_ptr().add(CONTEXT_EIP).cast::<u32>()) as usize;
            let esp = std::ptr::read_unaligned(context.bytes.as_ptr().add(CONTEXT_ESP).cast::<u32>()) as usize;
            let ebp = std::ptr::read_unaligned(context.bytes.as_ptr().add(CONTEXT_EBP).cast::<u32>()) as usize;
            place(&mut line, eip);
            line.push(". On the stack:");
            stack(&mut line, esp, 0, MAX_FRAMES);
            line.push("; callers:");
            if callers(&mut line, ebp, esp) == 0 {
                line.push(" none by frame pointers");
            }
        } else {
            line.push("(its registers couldn't be read)");
        }
        ResumeThread(thread);
    } else {
        line.push("(it couldn't be suspended)");
    }
    CloseHandle(thread);
    if with_doing {
        line.push("; the game was: ");
        doing(&mut line);
    }
    append(line.bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_games_own_deliberate_crash_is_known_by_its_code() {
        let on_purpose: [u8; 10] = [0xc7, 0x05, 0, 0, 0, 0, 1, 0, 0, 0];
        assert!(unsafe { deliberate(on_purpose.as_ptr() as usize) });
        let other: [u8; 10] = [0x8b, 0x80, 0x38, 5, 0, 0, 0, 0, 0, 0];
        assert!(!unsafe { deliberate(other.as_ptr() as usize) });
        assert!(!unsafe { deliberate(0) });
    }

    #[test]
    fn a_line_keeps_its_end_when_cut() {
        let mut line = Line::new();
        line.push(&"x".repeat(2000));
        let bytes = line.bytes();
        assert_eq!(bytes.len(), 1024);
        assert_eq!(bytes.last(), Some(&b'\n'));
        let mut line = Line::new();
        let _ = write!(line, "at {:#x}", 0x5b9b03);
        assert_eq!(line.bytes(), b"at 0x5b9b03\n");
    }

    #[test]
    fn readable_runs_across_regions() {
        // Two pages: read-write, then read-only. Two regions to VirtualQuery, all readable.
        let page = region::page::size();
        let mem = region::alloc(page * 2, region::Protection::READ_WRITE).unwrap();
        let base = mem.as_ptr::<u8>() as usize;
        unsafe { region::protect((base + page) as *const u8, page, region::Protection::READ).unwrap() };
        unsafe {
            assert!(readable(base + page - 16, 32), "a buffer over the regions' edge");
            assert!(readable(base, page * 2));
            assert!(!readable(base, page * 2 + 1), "one byte past the allocation");
            // The second page made unreadable: the same buffer isn't.
            region::protect((base + page) as *const u8, page, region::Protection::NONE).unwrap();
            assert!(!readable(base + page - 16, 32));
            assert!(readable(base, page));
        }
    }
}
