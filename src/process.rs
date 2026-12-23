//! Windows 进程内存读写 / 特征码扫描
#![allow(clippy::missing_safety_doc)]

use anyhow::{anyhow, bail, Result};
use std::ffi::c_void;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::Debug::{
    FlushInstructionCache, ReadProcessMemory, WriteProcessMemory,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, Process32FirstW, Process32NextW,
    MODULEENTRY32W, PROCESSENTRY32W, TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Memory::{
    VirtualProtectEx, VirtualQueryEx, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_EXECUTE_READWRITE,
    PAGE_GUARD, PAGE_NOACCESS,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ,
    PROCESS_VM_WRITE,
};

fn wide_to_string(w: &[u16]) -> String {
    let len = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..len])
}

pub struct GameProcess {
    pub pid: u32,
    handle: HANDLE,
    pub module_base: usize,
    pub module_size: usize,
}

// HANDLE 是裸指针，但进程句柄可以安全地跨线程使用
unsafe impl Send for GameProcess {}
unsafe impl Sync for GameProcess {}

impl Drop for GameProcess {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.handle) };
    }
}

impl GameProcess {
    pub fn attach(process_name: &str, module_name: &str) -> Result<Self> {
        let pid = find_pid(process_name)?.ok_or_else(|| anyhow!("未找到进程 {process_name}，请先启动游戏"))?;
        let access = PROCESS_VM_READ | PROCESS_VM_WRITE | PROCESS_VM_OPERATION | PROCESS_QUERY_INFORMATION;
        let handle = unsafe { OpenProcess(access, 0, pid) };
        if handle.is_null() {
            bail!("OpenProcess 失败，请以管理员身份运行修改器");
        }
        let (module_base, module_size) = find_module(pid, module_name)?
            .ok_or_else(|| anyhow!("未找到模块 {module_name}"))?;
        Ok(Self { pid, handle, module_base, module_size })
    }

    pub fn is_alive(&self) -> bool {
        let mut b = [0u8; 1];
        self.read_bytes(self.module_base, &mut b).is_ok()
    }

    pub fn read_bytes(&self, addr: usize, buf: &mut [u8]) -> Result<()> {
        let mut read = 0usize;
        let ok = unsafe {
            ReadProcessMemory(self.handle, addr as *const c_void, buf.as_mut_ptr() as *mut c_void, buf.len(), &mut read)
        };
        if ok == 0 || read != buf.len() {
            bail!("读取内存失败 @ {addr:#X}");
        }
        Ok(())
    }

    pub fn write_bytes(&self, addr: usize, data: &[u8]) -> Result<()> {
        let mut written = 0usize;
        let ok = unsafe {
            WriteProcessMemory(self.handle, addr as *const c_void, data.as_ptr() as *const c_void, data.len(), &mut written)
        };
        if ok == 0 || written != data.len() {
            bail!("写入内存失败 @ {addr:#X}");
        }
        Ok(())
    }

    /// 写代码段：临时改页面属性为可写
    pub fn patch_code(&self, addr: usize, data: &[u8]) -> Result<()> {
        let mut old = 0u32;
        unsafe {
            if VirtualProtectEx(self.handle, addr as *const c_void, data.len(), PAGE_EXECUTE_READWRITE, &mut old) == 0 {
                bail!("VirtualProtectEx 失败 @ {addr:#X}");
            }
        }
        let r = self.write_bytes(addr, data);
        unsafe {
            let mut tmp = 0u32;
            VirtualProtectEx(self.handle, addr as *const c_void, data.len(), old, &mut tmp);
            FlushInstructionCache(self.handle, addr as *const c_void, data.len());
        }
        r
    }

    /// 将目标代码洞区域设置为 PAGE_EXECUTE_READWRITE（用于含可写标志位的自触发汇编桩）
    pub fn make_rwx(&self, addr: usize, len: usize) -> Result<()> {
        let mut old = 0u32;
        unsafe {
            if VirtualProtectEx(self.handle, addr as *const c_void, len, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
                bail!("VirtualProtectEx(RWX) 失败 @ {addr:#X}");
            }
            FlushInstructionCache(self.handle, addr as *const c_void, len);
        }
        Ok(())
    }

    pub fn read<T: Copy + Default>(&self, addr: usize) -> Result<T> {
        let mut v = T::default();
        let buf = unsafe { std::slice::from_raw_parts_mut(&mut v as *mut T as *mut u8, std::mem::size_of::<T>()) };
        self.read_bytes(addr, buf)?;
        Ok(v)
    }

    pub fn write<T: Copy>(&self, addr: usize, v: T) -> Result<()> {
        let buf = unsafe { std::slice::from_raw_parts(&v as *const T as *const u8, std::mem::size_of::<T>()) };
        self.write_bytes(addr, buf)
    }

    /// 解析指针链: [[module+base]+o1]+o2 ... 返回最终地址
    #[allow(dead_code)]
    pub fn resolve_pointer(&self, base_offset: u64, offsets: &[u64]) -> Result<usize> {
        if base_offset == 0 {
            bail!("指针链尚未配置 (trainer.toml [stamina].base_offset = 0)");
        }
        let mut addr = self.module_base + base_offset as usize;
        for &off in offsets {
            let p: u64 = self.read(addr)?;
            if p == 0 {
                bail!("指针链断开 (当前不在比赛中?)");
            }
            addr = p as usize + off as usize;
        }
        Ok(addr)
    }

    /// 解析 RIP 相对寻址目标: 位于 instr_addr 的 7 字节指令 (如 48 8B 05 disp32)
    pub fn read_rip_target(&self, instr_addr: usize, disp_offset: usize, instr_len: usize) -> Result<usize> {
        let disp: i32 = self.read(instr_addr + disp_offset)?;
        Ok((instr_addr as i64 + instr_len as i64 + disp as i64) as usize)
    }

    /// 枚举整个用户空间中已提交、可写的内存区域 (私有堆 + 模块 .data)，跳过映射文件
    pub fn writable_regions(&self) -> Vec<(usize, usize)> {
        use windows_sys::Win32::System::Memory::{MEM_MAPPED, PAGE_EXECUTE_READWRITE as ERW, PAGE_READWRITE, PAGE_WRITECOPY};
        let mut out = Vec::new();
        let mut addr: usize = 0x10000;
        while addr < 0x7FFF_FFFF_0000 {
            let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            let r = unsafe {
                VirtualQueryEx(self.handle, addr as *const c_void, &mut mbi, std::mem::size_of::<MEMORY_BASIC_INFORMATION>())
            };
            if r == 0 {
                break;
            }
            let base = mbi.BaseAddress as usize;
            let prot = mbi.Protect & 0xFF;
            let writable = prot == PAGE_READWRITE || prot == ERW || prot == PAGE_WRITECOPY;
            let include_mapped = std::env::var_os("FC_SCAN_MAPPED").is_some();
            if mbi.State == MEM_COMMIT && writable && (mbi.Protect & PAGE_GUARD) == 0 && (include_mapped || mbi.Type != MEM_MAPPED) {
                out.push((base, mbi.RegionSize));
            }
            addr = base + mbi.RegionSize;
        }
        out
    }

    /// 在模块范围内扫描所有匹配特征码的地址
    pub fn aob_scan_all(&self, signature: &str) -> Result<Vec<usize>> {
        let pattern = parse_signature(signature)?;
        let start = self.module_base;
        let end = self.module_base + self.module_size;
        let mut addr = start;
        let mut matches = Vec::new();
        while addr < end {
            let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            let r = unsafe {
                VirtualQueryEx(self.handle, addr as *const c_void, &mut mbi, std::mem::size_of::<MEMORY_BASIC_INFORMATION>())
            };
            if r == 0 {
                break;
            }
            let region_start = mbi.BaseAddress as usize;
            let region_end = (region_start + mbi.RegionSize).min(end);
            let readable = mbi.State == MEM_COMMIT && (mbi.Protect & (PAGE_GUARD | PAGE_NOACCESS)) == 0;
            if readable && region_end > addr {
                let mut buf = vec![0u8; region_end - addr];
                if self.read_bytes(addr, &mut buf).is_ok() {
                    let mut pos = 0;
                    while pos + pattern.len() <= buf.len() {
                        if let Some(i) = find_pattern(&buf[pos..], &pattern) {
                            matches.push(addr + pos + i);
                            pos += i + 1;
                        } else {
                            break;
                        }
                    }
                }
            }
            addr = region_start + mbi.RegionSize;
        }
        Ok(matches)
    }

    /// 在模块范围内扫描特征码 (要求唯一命中)
    pub fn aob_scan(&self, signature: &str) -> Result<usize> {
        let matches = self.aob_scan_all(signature)?;
        match matches.as_slice() {
            [] => bail!("特征码未找到，请更新 trainer.toml 中的 signature"),
            [only] => Ok(*only),
            many => bail!("特征码命中了 {} 处（不唯一），请加长 signature", many.len()),
        }
    }
}

#[allow(dead_code)]
pub fn parse_hex_bytes(hex: &str) -> Result<Vec<u8>> {
    hex.split_whitespace()
        .map(|t| u8::from_str_radix(t, 16).map_err(|_| anyhow!("十六进制字节格式错误: {t}")))
        .collect()
}

fn parse_signature(sig: &str) -> Result<Vec<Option<u8>>> {
    sig.split_whitespace()
        .map(|t| {
            if t == "??" || t == "?" {
                Ok(None)
            } else {
                u8::from_str_radix(t, 16).map(Some).map_err(|_| anyhow!("特征码格式错误: {t}"))
            }
        })
        .collect()
}

fn find_pattern(hay: &[u8], pat: &[Option<u8>]) -> Option<usize> {
    if pat.is_empty() || hay.len() < pat.len() {
        return None;
    }
    (0..=hay.len() - pat.len()).find(|&i| pat.iter().enumerate().all(|(j, b)| b.map_or(true, |b| hay[i + j] == b)))
}

fn find_pid(name: &str) -> Result<Option<u32>> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            bail!("CreateToolhelp32Snapshot 失败");
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = None;
        if Process32FirstW(snap, &mut e) != 0 {
            loop {
                if wide_to_string(&e.szExeFile).eq_ignore_ascii_case(name) {
                    found = Some(e.th32ProcessID);
                    break;
                }
                if Process32NextW(snap, &mut e) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        Ok(found)
    }
}

fn find_module(pid: u32, name: &str) -> Result<Option<(usize, usize)>> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid);
        if snap == INVALID_HANDLE_VALUE {
            bail!("无法枚举模块 (需要管理员权限?)");
        }
        let mut e: MODULEENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<MODULEENTRY32W>() as u32;
        let mut found = None;
        if Module32FirstW(snap, &mut e) != 0 {
            loop {
                if wide_to_string(&e.szModule).eq_ignore_ascii_case(name) {
                    found = Some((e.modBaseAddr as usize, e.modBaseSize as usize));
                    break;
                }
                if Module32NextW(snap, &mut e) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        Ok(found)
    }
}
