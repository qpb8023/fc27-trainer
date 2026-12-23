//! 硬件写入断点：找出“是什么指令改写了这个地址”(类似 CE 的 Find out what writes)
//! 短暂以调试器身份附加，在所有线程的 DR0 设置写断点，收集命中的 RIP 后立即分离。
use crate::process::GameProcess;
use anyhow::{bail, Result};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Diagnostics::Debug::*;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows_sys::Win32::System::Threading::{
    OpenThread, ResumeThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_SET_CONTEXT,
    THREAD_SUSPEND_RESUME,
};

const CTX_FLAGS: u32 = 0x0010_0000 | 0x1 | 0x2 | 0x10; // CONTROL | INTEGER | DEBUG_REGISTERS (AMD64)
const DBG_CONTINUE_: i32 = 0x0001_0002;
const DBG_NOT_HANDLED: i32 = 0x8001_0001u32 as i32;
const STATUS_SINGLE_STEP: i32 = 0x8000_0004u32 as i32;
const STATUS_BREAKPOINT: i32 = 0x8000_0003u32 as i32;

#[repr(C, align(16))]
struct AlignedCtx(CONTEXT);

fn new_ctx() -> Box<AlignedCtx> {
    let mut c: Box<AlignedCtx> = Box::new(unsafe { std::mem::zeroed() });
    c.0.ContextFlags = CTX_FLAGS;
    c
}

/// rw_bits: 1 = 写断点, 3 = 读写断点
fn set_dr(h: HANDLE, addr: usize, len: u8, rw_bits: u64, enable: bool, suspend: bool) -> bool {
    let mut c = new_ctx();
    unsafe {
        if suspend && SuspendThread(h) == u32::MAX {
            return false;
        }
        let ok = if GetThreadContext(h, &mut c.0) != 0 {
            if enable {
                let len_bits: u64 = match len {
                    1 => 0,
                    2 => 1,
                    8 => 2,
                    _ => 3,
                };
                c.0.Dr0 = addr as u64;
                c.0.Dr7 = (c.0.Dr7 & !0x000F_0003) | 1 | ((rw_bits & 3) << 16) | (len_bits << 18);
            } else {
                c.0.Dr0 = 0;
                c.0.Dr7 &= !0x000F_0003;
            }
            c.0.Dr6 = 0;
            SetThreadContext(h, &c.0) != 0
        } else {
            false
        };
        if suspend {
            ResumeThread(h);
        }
        ok
    }
}

fn for_each_thread(pid: u32, mut f: impl FnMut(HANDLE)) {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        let mut e: THREADENTRY32 = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        if Thread32First(snap, &mut e) != 0 {
            loop {
                if e.th32OwnerProcessID == pid {
                    let h = OpenThread(THREAD_GET_CONTEXT | THREAD_SET_CONTEXT | THREAD_SUSPEND_RESUME, 0, e.th32ThreadID);
                    if !h.is_null() {
                        f(h);
                        CloseHandle(h);
                    }
                }
                if Thread32Next(snap, &mut e) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
}

pub struct Hit {
    pub count: usize,
    pub regs: String,
}

pub fn find_writers(p: &GameProcess, addr: usize, len: u8, secs: u64) -> Result<BTreeMap<u64, Hit>> {
    find_accessors(p, addr, len, secs, 1)
}

pub fn find_accessors(p: &GameProcess, addr: usize, len: u8, secs: u64, rw_bits: u64) -> Result<BTreeMap<u64, Hit>> {
    let pid = p.pid;
    unsafe {
        if DebugActiveProcess(pid) == 0 {
            bail!("DebugActiveProcess 失败 (需要管理员权限，或进程拒绝调试)");
        }
        DebugSetProcessKillOnExit(0);
    }
    let mut hits: BTreeMap<u64, Hit> = BTreeMap::new();
    let mut armed = false;
    let mut disarmed = false;
    let mut arm_time = Instant::now();
    let attach_time = Instant::now();
    let mut ev: DEBUG_EVENT = unsafe { std::mem::zeroed() };
    loop {
        let expired = armed && arm_time.elapsed() > Duration::from_secs(secs);
        let timeout = if expired { 50 } else { 100 };
        let got = unsafe { WaitForDebugEvent(&mut ev, timeout) } != 0;
        if !got {
            if expired {
                if !disarmed {
                    for_each_thread(pid, |h| {
                        set_dr(h, addr, len, rw_bits, false, true);
                    });
                    #[allow(unused_assignments)]
                    {
                        disarmed = true;
                    }
                }
                break;
            }
            if !armed && attach_time.elapsed() > Duration::from_secs(3) {
                for_each_thread(pid, |h| {
                    set_dr(h, addr, len, rw_bits, true, true);
                });
                armed = true;
                arm_time = Instant::now();
            }
            continue;
        }
        let mut status = DBG_CONTINUE_;
        unsafe {
            match ev.dwDebugEventCode {
                CREATE_PROCESS_DEBUG_EVENT => {
                    let i = ev.u.CreateProcessInfo;
                    if !i.hFile.is_null() {
                        CloseHandle(i.hFile);
                    }
                }
                LOAD_DLL_DEBUG_EVENT => {
                    let i = ev.u.LoadDll;
                    if !i.hFile.is_null() {
                        CloseHandle(i.hFile);
                    }
                }
                CREATE_THREAD_DEBUG_EVENT => {
                    if armed && !disarmed {
                        set_dr(ev.u.CreateThread.hThread, addr, len, rw_bits, true, false);
                    }
                }
                EXCEPTION_DEBUG_EVENT => {
                    let rec = ev.u.Exception.ExceptionRecord;
                    if rec.ExceptionCode == STATUS_BREAKPOINT && !armed {
                        // 附加时系统注入的断点：此刻所有线程已暂停，直接布防
                        for_each_thread(pid, |h| {
                            set_dr(h, addr, len, rw_bits, true, false);
                        });
                        armed = true;
                        arm_time = Instant::now();
                    } else if rec.ExceptionCode == STATUS_SINGLE_STEP {
                        let h = OpenThread(THREAD_GET_CONTEXT | THREAD_SET_CONTEXT, 0, ev.dwThreadId);
                        let mut ours = false;
                        if !h.is_null() {
                            let mut c = new_ctx();
                            if GetThreadContext(h, &mut c.0) != 0 {
                                if (c.0.Dr6 & 1) != 0 || disarmed {
                                    ours = true;
                                    if !disarmed {
                                        let x = &c.0;
                                        let e = hits.entry(x.Rip).or_insert(Hit { count: 0, regs: String::new() });
                                        e.count += 1;
                                        if e.regs.is_empty() {
                                            e.regs = format!(
                                                "RAX={:X} RBX={:X} RCX={:X} RDX={:X} RSI={:X} RDI={:X} RBP={:X} RSP={:X} R8={:X} R9={:X} R10={:X} R11={:X} R12={:X} R13={:X} R14={:X} R15={:X}",
                                                x.Rax, x.Rbx, x.Rcx, x.Rdx, x.Rsi, x.Rdi, x.Rbp, x.Rsp, x.R8, x.R9, x.R10, x.R11, x.R12, x.R13, x.R14, x.R15
                                            );
                                        }
                                    } else {
                                        c.0.Dr0 = 0;
                                        c.0.Dr7 &= !0x000F_0003;
                                    }
                                    c.0.Dr6 = 0;
                                    SetThreadContext(h, &c.0);
                                }
                            }
                            CloseHandle(h);
                        }
                        if !ours && ev.u.Exception.dwFirstChance != 0 {
                            status = DBG_NOT_HANDLED;
                        }
                    } else if ev.u.Exception.dwFirstChance != 0 {
                        status = DBG_NOT_HANDLED;
                    }
                }
                EXIT_PROCESS_DEBUG_EVENT => {
                    ContinueDebugEvent(ev.dwProcessId, ev.dwThreadId, status);
                    let _ = DebugActiveProcessStop(pid);
                    bail!("游戏进程已退出");
                }
                _ => {}
            }
            // 时间到且此刻所有线程均处于调试暂停态：直接安全撤防
            if armed && !disarmed && arm_time.elapsed() > Duration::from_secs(secs) {
                for_each_thread(pid, |h| {
                    set_dr(h, addr, len, rw_bits, false, false);
                });
                disarmed = true;
            }
            ContinueDebugEvent(ev.dwProcessId, ev.dwThreadId, status);
        }
        if disarmed {
            break;
        }
    }
    // 再排空可能残留在队列中的单步事件，避免分离后进程收到未处理异常
    unsafe {
        while WaitForDebugEvent(&mut ev, 80) != 0 {
            let mut st = DBG_CONTINUE_;
            if ev.dwDebugEventCode == EXCEPTION_DEBUG_EVENT {
                let code = ev.u.Exception.ExceptionRecord.ExceptionCode;
                if code == STATUS_SINGLE_STEP {
                    let h = OpenThread(THREAD_GET_CONTEXT | THREAD_SET_CONTEXT, 0, ev.dwThreadId);
                    if !h.is_null() {
                        set_dr(h, addr, len, rw_bits, false, false);
                        CloseHandle(h);
                    }
                } else if ev.u.Exception.dwFirstChance != 0 {
                    st = DBG_NOT_HANDLED;
                }
            }
            ContinueDebugEvent(ev.dwProcessId, ev.dwThreadId, st);
        }
        DebugActiveProcessStop(pid);
    }
    Ok(hits)
}
