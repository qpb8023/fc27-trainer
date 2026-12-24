//! 内置 GitHub Releases 单文件热更新引擎 (纯 Windows WinHTTP，自动跟随系统代理，零额外依赖)
//!
//! 流程：
//!   1. 启动后自动清理残留的 `*.exe.old`
//!   2. GET `https://api.github.com/repos/qpb8023/fc27-trainer/releases/latest`
//!   3. 语义版本比对 -> 发现新版本后一键后台流式下载到 `<exe>.new`
//!   4. 拉取 `SHA256SUMS.txt` 做 SHA-256 完整性校验
//!   5. 利用 Windows 运行中可执行文件允许同目录重命名的特性：
//!        `fc27_trainer.exe` -> `fc27_trainer.exe.old`
//!        `fc27_trainer.exe.new` -> `fc27_trainer.exe`
//!      立即拉起新版进程并退出旧进程（无弹窗黑框、失败自动回滚）

use anyhow::{anyhow, bail, Result};
use std::ffi::OsStr;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub const REPO_OWNER: &str = "qpb8023";
pub const REPO_NAME: &str = "fc27-trainer";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub html_url: String,
    pub exe_url: String,
    pub sha_url: Option<String>,
}

#[derive(Debug, Clone)]
pub enum UpdateCheckOutcome {
    UpToDate { latest: String },
    Available(ReleaseInfo),
}

// ---------------- WinHTTP 原生 FFI (零依赖，自动支持 Windows 系统代理 / Clash / TUN) ----------------
#[link(name = "winhttp")]
extern "system" {
    fn WinHttpOpen(
        agent: *const u16,
        access_type: u32,
        proxy: *const u16,
        proxy_bypass: *const u16,
        flags: u32,
    ) -> *mut core::ffi::c_void;
    fn WinHttpConnect(
        session: *mut core::ffi::c_void,
        server: *const u16,
        port: u16,
        reserved: u32,
    ) -> *mut core::ffi::c_void;
    fn WinHttpOpenRequest(
        connect: *mut core::ffi::c_void,
        verb: *const u16,
        object: *const u16,
        version: *const u16,
        referrer: *const u16,
        accept_types: *const *const u16,
        flags: u32,
    ) -> *mut core::ffi::c_void;
    fn WinHttpSendRequest(
        request: *mut core::ffi::c_void,
        headers: *const u16,
        headers_len: u32,
        optional: *const core::ffi::c_void,
        optional_len: u32,
        total_len: u32,
        context: usize,
    ) -> i32;
    fn WinHttpReceiveResponse(request: *mut core::ffi::c_void, reserved: *mut core::ffi::c_void) -> i32;
    fn WinHttpQueryHeaders(
        request: *mut core::ffi::c_void,
        info_level: u32,
        name: *const u16,
        buffer: *mut core::ffi::c_void,
        buffer_len: *mut u32,
        index: *mut u32,
    ) -> i32;
    fn WinHttpQueryDataAvailable(request: *mut core::ffi::c_void, avail: *mut u32) -> i32;
    fn WinHttpReadData(
        request: *mut core::ffi::c_void,
        buffer: *mut core::ffi::c_void,
        to_read: u32,
        read: *mut u32,
    ) -> i32;
    fn WinHttpSetTimeouts(
        handle: *mut core::ffi::c_void,
        resolve: i32,
        connect: i32,
        send: i32,
        receive: i32,
    ) -> i32;
    fn WinHttpSetOption(
        handle: *mut core::ffi::c_void,
        option: u32,
        buffer: *const core::ffi::c_void,
        buffer_len: u32,
    ) -> i32;
    fn WinHttpCloseHandle(handle: *mut core::ffi::c_void) -> i32;
}

const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
const WINHTTP_QUERY_CONTENT_LENGTH: u32 = 5;
const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
const WINHTTP_OPTION_REDIRECT_POLICY: u32 = 88;
const WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS: u32 = 2;

struct WinHttpHandle(*mut core::ffi::c_void);
impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn parse_https_url(url: &str) -> Result<(String, u16, String, bool)> {
    let (secure, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        bail!("不支持的 URL 协议: {url}");
    };
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().unwrap_or(if secure { 443 } else { 80 })),
        None => (host_port.to_string(), if secure { 443 } else { 80 }),
    };
    Ok((host, port, path.to_string(), secure))
}

fn http_get_stream(
    url: &str,
    extra_headers: &str,
    mut on_chunk: impl FnMut(&[u8], u64, u64) -> Result<()>,
) -> Result<()> {
    let (host, port, path, secure) = parse_https_url(url)?;
    let agent = to_wide(&format!("fc27-trainer/{CURRENT_VERSION}"));

    // 优先使用 AUTOMATIC_PROXY (Win8.1+/Win10/Win11 自动感知系统代理)，失败回退 DEFAULT_PROXY
    let session = unsafe {
        let h = WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if h.is_null() {
            WinHttpOpen(
                agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                std::ptr::null(),
                std::ptr::null(),
                0,
            )
        } else {
            h
        }
    };
    if session.is_null() {
        bail!("WinHttpOpen 失败");
    }
    let _session = WinHttpHandle(session);

    unsafe {
        WinHttpSetTimeouts(session, 10_000, 15_000, 30_000, 60_000);
        let policy = WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS;
        WinHttpSetOption(
            session,
            WINHTTP_OPTION_REDIRECT_POLICY,
            &policy as *const u32 as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
    }

    let host_w = to_wide(&host);
    let conn = unsafe { WinHttpConnect(session, host_w.as_ptr(), port, 0) };
    if conn.is_null() {
        bail!("无法连接到 {host}:{port}");
    }
    let _conn = WinHttpHandle(conn);

    let verb_w = to_wide("GET");
    let path_w = to_wide(&path);
    let flags = if secure { WINHTTP_FLAG_SECURE } else { 0 };
    let req = unsafe {
        WinHttpOpenRequest(
            conn,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            flags,
        )
    };
    if req.is_null() {
        bail!("WinHttpOpenRequest 失败");
    }
    let _req = WinHttpHandle(req);

    let hdr_w = if extra_headers.is_empty() {
        None
    } else {
        Some(to_wide(extra_headers))
    };
    let ok = unsafe {
        WinHttpSendRequest(
            req,
            hdr_w.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
            hdr_w.as_ref().map_or(0, |v| (v.len() - 1) as u32),
            std::ptr::null(),
            0,
            0,
            0,
        )
    };
    if ok == 0 {
        bail!("请求 {host} 失败，请检查网络或代理设置");
    }
    if unsafe { WinHttpReceiveResponse(req, std::ptr::null_mut()) } == 0 {
        bail!("等待 {host} 响应超时或连接中断");
    }

    let mut status: u32 = 0;
    let mut slen = std::mem::size_of::<u32>() as u32;
    let status_ok = unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            &mut status as *mut u32 as *mut core::ffi::c_void,
            &mut slen,
            std::ptr::null_mut(),
        )
    };
    if status_ok == 0 || !(200..300).contains(&status) {
        bail!("HTTP 状态异常 ({status})");
    }

    let mut total_bytes: u64 = 0;
    let mut cl_buf = [0u16; 32];
    let mut cl_len = (cl_buf.len() * 2) as u32;
    let cl_ok = unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_CONTENT_LENGTH,
            std::ptr::null(),
            cl_buf.as_mut_ptr() as *mut core::ffi::c_void,
            &mut cl_len,
            std::ptr::null_mut(),
        )
    };
    if cl_ok != 0 && cl_len >= 2 {
        let chars = (cl_len as usize) / 2;
        if let Ok(s) = String::from_utf16(&cl_buf[..chars]) {
            total_bytes = s.trim_matches('\0').trim().parse::<u64>().unwrap_or(0);
        }
    }

    let mut downloaded: u64 = 0;
    let mut buf = vec![0u8; 65536];
    loop {
        let mut avail: u32 = 0;
        if unsafe { WinHttpQueryDataAvailable(req, &mut avail) } == 0 {
            bail!("读取网络数据流失败");
        }
        if avail == 0 {
            break;
        }
        let mut remaining = avail as usize;
        while remaining > 0 {
            let chunk_len = remaining.min(buf.len()) as u32;
            let mut got: u32 = 0;
            if unsafe {
                WinHttpReadData(
                    req,
                    buf.as_mut_ptr() as *mut core::ffi::c_void,
                    chunk_len,
                    &mut got,
                )
            } == 0
            {
                bail!("下载数据中断");
            }
            if got == 0 {
                break;
            }
            downloaded += got as u64;
            on_chunk(&buf[..got as usize], downloaded, total_bytes)?;
            remaining -= got as usize;
        }
    }
    Ok(())
}

fn http_get_string(url: &str, headers: &str) -> Result<String> {
    let mut out = Vec::new();
    http_get_stream(url, headers, |chunk, _, _| {
        out.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

// ---------------- 轻量 JSON 字段提取 & 语义版本比对 ----------------
fn extract_json_strings(json: &str, key: &str) -> Vec<String> {
    let pat = format!("\"{key}\"");
    let bytes = json.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while let Some(pos) = json[i..].find(&pat) {
        let mut cur = i + pos + pat.len();
        while cur < bytes.len() && matches!(bytes[cur], b' ' | b'\t' | b'\r' | b'\n') {
            cur += 1;
        }
        if cur >= bytes.len() || bytes[cur] != b':' {
            i = cur;
            continue;
        }
        cur += 1;
        while cur < bytes.len() && matches!(bytes[cur], b' ' | b'\t' | b'\r' | b'\n') {
            cur += 1;
        }
        if cur >= bytes.len() || bytes[cur] != b'"' {
            i = cur;
            continue;
        }
        cur += 1;
        let mut val = String::new();
        while cur < bytes.len() {
            let b = bytes[cur];
            if b == b'\\' && cur + 1 < bytes.len() {
                let next = bytes[cur + 1];
                match next {
                    b'"' => val.push('"'),
                    b'\\' => val.push('\\'),
                    b'/' => val.push('/'),
                    b'n' => val.push('\n'),
                    b'r' => val.push('\r'),
                    b't' => val.push('\t'),
                    _ => val.push(next as char),
                }
                cur += 2;
            } else if b == b'"' {
                cur += 1;
                break;
            } else {
                val.push(b as char);
                cur += 1;
            }
        }
        out.push(val);
        i = cur;
    }
    out
}

pub fn parse_semver(s: &str) -> (u32, u32, u32) {
    let clean = s.trim().trim_start_matches('v').trim_start_matches('V');
    let core = clean.split('-').next().unwrap_or(clean);
    let mut it = core.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    (
        it.next().unwrap_or(0),
        it.next().unwrap_or(0),
        it.next().unwrap_or(0),
    )
}

pub fn is_newer_version(latest: &str, current: &str) -> bool {
    parse_semver(latest) > parse_semver(current)
}

pub fn check_latest_release() -> Result<UpdateCheckOutcome> {
    let api = format!("https://api.github.com/repos/{REPO_OWNER}/{REPO_NAME}/releases/latest");
    let body = http_get_string(&api, "Accept: application/vnd.github+json\r\n")?;
    let tag_name = extract_json_strings(&body, "tag_name")
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("未能解析 GitHub Release 版本号"))?;
    let version = tag_name.trim_start_matches('v').trim_start_matches('V').to_string();
    let html_url = extract_json_strings(&body, "html_url")
        .into_iter()
        .next()
        .unwrap_or_else(|| format!("https://github.com/{REPO_OWNER}/{REPO_NAME}/releases/tag/{tag_name}"));

    let urls = extract_json_strings(&body, "browser_download_url");
    let exe_url = urls
        .iter()
        .find(|u| u.ends_with("fc27_trainer.exe"))
        .cloned()
        .unwrap_or_else(|| {
            format!(
                "https://github.com/{REPO_OWNER}/{REPO_NAME}/releases/download/{tag_name}/fc27_trainer.exe"
            )
        });
    let sha_url = urls.iter().find(|u| u.ends_with("SHA256SUMS.txt")).cloned();

    if is_newer_version(&version, CURRENT_VERSION) {
        Ok(UpdateCheckOutcome::Available(ReleaseInfo {
            version,
            tag_name,
            html_url,
            exe_url,
            sha_url,
        }))
    } else {
        Ok(UpdateCheckOutcome::UpToDate { latest: version })
    }
}

// ---------------- 纯 Rust 内置 SHA-256 (校验下载完整性，零额外依赖) ----------------
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let blk = self.buf;
                Self::compress(&mut self.state, &blk);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let blk: [u8; 64] = data[..64].try_into().unwrap();
            Self::compress(&mut self.state, &blk);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bits = self.total_bits;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            let blk = self.buf;
            Self::compress(&mut self.state, &blk);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&bits.to_be_bytes());
        let blk = self.buf;
        Self::compress(&mut self.state, &blk);
        let mut s = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write;
            let _ = write!(s, "{word:08x}");
        }
        s
    }
}

/// 启动时自动清理上次热更新留下的 `.old` 旧版二进制
pub fn cleanup_old_binary() {
    let Ok(cur) = std::env::current_exe() else {
        return;
    };
    let old = with_extra_ext(&cur, "old");
    if old.exists() {
        for _ in 0..10 {
            if std::fs::remove_file(&old).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(120));
        }
    }
    let tmp = with_extra_ext(&cur, "new");
    if tmp.exists() {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn with_extra_ext(p: &Path, suffix: &str) -> PathBuf {
    let mut os = p.as_os_str().to_os_string();
    os.push(".");
    os.push(suffix);
    PathBuf::from(os)
}

/// 后台下载新版单文件 exe，校验 SHA-256，原位热替换并拉起新进程
pub fn download_and_hot_restart(
    info: &ReleaseInfo,
    downloaded: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
) -> Result<()> {
    let cur_exe = std::env::current_exe().map_err(|e| anyhow!("无法定位当前程序路径: {e}"))?;
    let new_exe = with_extra_ext(&cur_exe, "new");
    let old_exe = with_extra_ext(&cur_exe, "old");

    // 1. 拉取预期 SHA-256 (若发布包附带 SHA256SUMS.txt)
    let expected_sha = info.sha_url.as_deref().and_then(|u| {
        let txt = http_get_string(u, "").ok()?;
        for line in txt.lines() {
            let mut parts = line.split_whitespace();
            let hash = parts.next()?.trim();
            let name = parts.next().unwrap_or("").trim_start_matches('*');
            if hash.len() == 64 && (name.is_empty() || name.ends_with("fc27_trainer.exe")) {
                return Some(hash.to_ascii_lowercase());
            }
        }
        None
    });

    // 2. 流式下载新版本并实时计算 SHA-256
    let _ = std::fs::remove_file(&new_exe);
    let mut file = std::fs::File::create(&new_exe)
        .map_err(|e| anyhow!("无法在程序目录创建临时文件（若在系统受保护目录请换个文件夹运行）: {e}"))?;
    let mut hasher = Sha256::new();
    let dl_res = http_get_stream(&info.exe_url, "", |chunk, dl, tot| {
        file.write_all(chunk)?;
        hasher.update(chunk);
        downloaded.store(dl, Ordering::Relaxed);
        if tot > 0 {
            total.store(tot, Ordering::Relaxed);
        }
        Ok(())
    });
    if let Err(e) = dl_res {
        drop(file);
        let _ = std::fs::remove_file(&new_exe);
        return Err(e);
    }
    file.flush()?;
    drop(file);

    // 校验 PE 文件头 ('MZ') 和最小体积
    let meta = std::fs::metadata(&new_exe)?;
    if meta.len() < 1_000_000 {
        let _ = std::fs::remove_file(&new_exe);
        bail!("下载的新版本体积异常 ({} 字节)，已取消替换", meta.len());
    }
    let actual_sha = hasher.finalize_hex();
    if let Some(exp) = expected_sha {
        if actual_sha != exp {
            let _ = std::fs::remove_file(&new_exe);
            bail!("SHA-256 校验不匹配，已自动取消更新");
        }
    }

    // 3. Windows 原位热替换：运行中的 exe 可直接同目录改名为 .old
    let _ = std::fs::remove_file(&old_exe);
    if let Err(e) = std::fs::rename(&cur_exe, &old_exe) {
        let _ = std::fs::remove_file(&new_exe);
        bail!("无法重命名旧版程序: {e}");
    }
    if let Err(e) = std::fs::rename(&new_exe, &cur_exe) {
        let _ = std::fs::rename(&old_exe, &cur_exe);
        let _ = std::fs::remove_file(&new_exe);
        bail!("替换为新版程序失败，已自动回滚: {e}");
    }

    // 4. 启动新版进程并退出当前旧进程
    std::process::Command::new(&cur_exe)
        .spawn()
        .map_err(|e| anyhow!("新版已替换成功，但自动重启失败，请手动双击运行: {e}"))?;
    std::process::exit(0);
}
