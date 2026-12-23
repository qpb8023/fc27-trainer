//! 简易内存扫描器 (类似 Cheat Engine 的首次/再次扫描)，结果保存到 scan_state.bin
use crate::process::GameProcess;
use anyhow::{bail, Result};
use std::io::{Read, Write};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum VType {
    F32,
    I32,
    F64,
}

impl VType {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "f32" | "float" => VType::F32,
            "i32" | "int" => VType::I32,
            "f64" | "double" => VType::F64,
            _ => bail!("类型只能是 f32 / i32 / f64"),
        })
    }
    fn size(self) -> usize {
        match self {
            VType::F64 => 8,
            _ => 4,
        }
    }
    fn id(self) -> u8 {
        self as u8
    }
    fn from_id(i: u8) -> Self {
        match i {
            1 => VType::I32,
            2 => VType::F64,
            _ => VType::F32,
        }
    }
    fn decode(self, b: &[u8]) -> f64 {
        match self {
            VType::F32 => f32::from_le_bytes(b[..4].try_into().unwrap()) as f64,
            VType::I32 => i32::from_le_bytes(b[..4].try_into().unwrap()) as f64,
            VType::F64 => f64::from_le_bytes(b[..8].try_into().unwrap()),
        }
    }
}

pub struct ScanState {
    pub vtype: VType,
    pub hits: Vec<(u64, f64)>, // 地址, 上次的值
}

const STATE_FILE: &str = "scan_state.bin";

impl ScanState {
    pub fn save(&self) -> Result<()> {
        let mut f = std::io::BufWriter::new(std::fs::File::create(STATE_FILE)?);
        f.write_all(&[self.vtype.id()])?;
        f.write_all(&(self.hits.len() as u64).to_le_bytes())?;
        for (a, v) in &self.hits {
            f.write_all(&a.to_le_bytes())?;
            f.write_all(&v.to_le_bytes())?;
        }
        Ok(())
    }
    pub fn load() -> Result<Self> {
        let mut data = Vec::new();
        std::fs::File::open(STATE_FILE)?.read_to_end(&mut data)?;
        let vtype = VType::from_id(data[0]);
        let n = u64::from_le_bytes(data[1..9].try_into()?) as usize;
        let mut hits = Vec::with_capacity(n);
        for i in 0..n {
            let o = 9 + i * 16;
            let a = u64::from_le_bytes(data[o..o + 8].try_into()?);
            let v = f64::from_le_bytes(data[o + 8..o + 16].try_into()?);
            hits.push((a, v));
        }
        Ok(Self { vtype, hits })
    }
}

/// 首次扫描：在所有可写内存中找值落在 [min, max] 的地址 (4 字节对齐)
pub fn first_scan(p: &GameProcess, vtype: VType, min: f64, max: f64) -> Result<ScanState> {
    let sz = vtype.size();
    // 切成 16MB 的块，多线程并行读取
    let mut chunks = Vec::new();
    for (base, len) in p.writable_regions() {
        let mut off = 0;
        while off < len {
            let c = (len - off).min(16 << 20);
            chunks.push((base + off, c));
            off += c;
        }
    }
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(8);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let total = std::sync::atomic::AtomicUsize::new(0);
    let mut hits: Vec<(u64, f64)> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut local = Vec::new();
                    let mut buf = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(&(addr, len)) = chunks.get(i) else { break };
                        buf.resize(len, 0);
                        if p.read_bytes(addr, &mut buf).is_err() {
                            continue;
                        }
                        total.fetch_add(len, std::sync::atomic::Ordering::Relaxed);
                        let mut j = 0;
                        while j + sz <= len {
                            let v = vtype.decode(&buf[j..]);
                            if v >= min && v <= max && v.is_finite() {
                                local.push(((addr + j) as u64, v));
                            }
                            j += 4;
                        }
                    }
                    local
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    hits.sort_unstable_by_key(|h| h.0);
    println!("已扫描 {} MB 可写内存 ({} 线程)", total.into_inner() >> 20, threads);
    Ok(ScanState { vtype, hits })
}

pub enum Filter {
    Range(f64, f64),
    Changed,
    Unchanged,
    Increased,
    Decreased,
    /// 变化量 / 参考变化量 落在 [lo, hi]
    Ratio(f64, f64, f64),
}

pub fn next_scan(p: &GameProcess, st: &mut ScanState, f: Filter) {
    let sz = st.vtype.size();
    let mut buf = [0u8; 8];
    st.hits.retain_mut(|(a, old)| {
        if p.read_bytes(*a as usize, &mut buf[..sz]).is_err() {
            return false;
        }
        let v = st.vtype.decode(&buf);
        let keep = match f {
            Filter::Range(lo, hi) => v >= lo && v <= hi,
            Filter::Changed => v != *old,
            Filter::Unchanged => v == *old,
            Filter::Increased => v > *old,
            Filter::Decreased => v < *old,
            Filter::Ratio(d, lo, hi) => {
                let r = (v - *old) / d;
                r >= lo && r <= hi
            }
        };
        *old = v;
        keep
    });
}

/// 统计 (当前值-上次值)/d 的分布，帮助找“换算后的源头”
pub fn ratio_hist(p: &GameProcess, st: &ScanState, d: f64) {
    use std::collections::HashMap;
    let sz = st.vtype.size();
    let mut buf = [0u8; 8];
    let mut m: HashMap<i64, (usize, Vec<(u64, f64)>)> = HashMap::new();
    for (a, old) in &st.hits {
        if p.read_bytes(*a as usize, &mut buf[..sz]).is_err() {
            continue;
        }
        let v = st.vtype.decode(&buf);
        let r = (v - old) / d;
        if r == 0.0 || !r.is_finite() {
            continue;
        }
        // 3 位有效数字分桶
        let e = r.abs().log10().floor();
        let q = (r / 10f64.powf(e - 2.0)).round() * 10f64.powf(e - 2.0);
        let key = (q * 1e6) as i64;
        let ent = m.entry(key).or_insert((0, Vec::new()));
        ent.0 += 1;
        if ent.1.len() < 4 {
            ent.1.push((*a, v));
        }
    }
    let mut v: Vec<_> = m.into_iter().collect();
    v.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
    for (k, (n, s)) in v.iter().take(40) {
        let samples: Vec<String> = s.iter().map(|(a, val)| format!("{a:#X}={val:.3}")).collect();
        println!("ratio {:>12.6}  x{:<7} {}", *k as f64 / 1e6, n, samples.join(" "));
    }
}

pub fn show(p: &GameProcess, st: &ScanState, limit: usize) {
    println!("共 {} 个结果 (类型 {:?})", st.hits.len(), st.vtype);
    let sz = st.vtype.size();
    let mut buf = [0u8; 8];
    for (a, _) in st.hits.iter().take(limit) {
        let cur = if p.read_bytes(*a as usize, &mut buf[..sz]).is_ok() {
            format!("{}", st.vtype.decode(&buf))
        } else {
            "??".into()
        };
        let rel = if (*a as usize) >= p.module_base && (*a as usize) < p.module_base + p.module_size {
            format!(" (FC27.exe+{:#X})", *a as usize - p.module_base)
        } else {
            String::new()
        };
        println!("  {a:#014X}{rel} = {cur}");
    }
}
