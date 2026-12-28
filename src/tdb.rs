//! 内置全内存 TDB 数据库直读 & 直改引擎 (FC27.exe v27.0.9383086 完整逆向，零 Live Editor 依赖)
//!
//! 链路 (全部已通过静态反汇编 + 实机验证):
//!   ServiceLocator (0xC3B6408 -> 哈希表 key=0x0AE932D0 -> [svc-8]+0x20) / g_FifaDatabase (+0xD8F1FB0)
//!     -> +0x08: tdb_db
//!       -> +0x10: tdb_storage (linked list head @ +0x10, next @ +0x08, table_id @ +0x40)
//!       -> +0x30: TableEntry[num_tables] (stride 0x68, num_tables @ +0x38)
//!         -> +0x10: u32 table_name_hash (IEEE CRC32 of `b & 0xDF`, init 0, no final XOR @ 0xAEFC7C)
//!         -> +0x14: i32 table_id
//!         -> +0x28: TDBRawTable* (cached; fallback: walk tdb_storage+0x10)
//!         -> +0x30: FieldDesc[num_fields] (stride 0x50, num_fields: u8 @ +0x38)
//!       -> TDBRawTable:
//!         -> +0x30: u64 record_buffer_ptr
//!         -> +0x38: u64 huffman_pool_ptr (EA 字节级 Huffman 字符串池)
//!         -> +0x44: u32 record_size_bytes
//!         -> +0x50: u32 huffman_pool_size
//!         -> +0x7C: u16 total_records
//!         -> +0x82: u8  num_raw_fields
//!         -> +0x84 + field_idx * 0x10: col_type (u32), bit_offset (u32), ..., bit_depth (u32 @ +0x0C)

use crate::config::{classify_player_origin, Config, PlayerOrigin, ALL_34_PLAYER_ATTRS};
use crate::process::GameProcess;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// 标准 IEEE CRC32 (0xEDB88320)，FC27.exe 0xAEFC7C 精确实现：
/// init = 0, 无最终取反，每字节先 `b & 0xDF` 再查表
pub fn tdb_hash(name: &str) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let tbl = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for i in 0..256u32 {
            let mut c = i;
            for _ in 0..8 {
                c = if (c & 1) != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
            }
            t[i as usize] = c;
        }
        t
    });
    let mut crc = 0u32;
    for &b in name.as_bytes() {
        let idx = ((crc ^ ((b & 0xDF) as u32)) & 0xFF) as usize;
        crc = (crc >> 8) ^ tbl[idx];
    }
    crc
}

fn is_valid_ptr(v: u64) -> bool {
    v >= 0x10000 && v < 0x0000_7FFF_FFFF_0000 && (v & 7) == 0
}

pub fn resolve_fifa_db_ptr(p: &GameProcess, cfg: &Config) -> usize {
    if !cfg.database.signature.trim().is_empty() {
        if let Ok(hit) = p.aob_scan(&cfg.database.signature) {
            if let Ok(target) = p.read_rip_target(hit + cfg.database.rip_offset, 3, 7) {
                if target > p.module_base && target < p.module_base + p.module_size {
                    return target;
                }
            }
        }
    }
    p.module_base + cfg.database.fallback_offset as usize
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct TdbField {
    pub hash: u32,
    pub field_idx: u8,
    pub col_type: u32,
    pub bit_offset: u32,
    pub bit_depth: u32,
    pub min_val: i32,
    pub max_val: i32,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct TdbTable {
    pub name: String,
    pub table_id: i32,
    pub raw_table_addr: usize,
    pub record_buf_addr: usize,
    pub huffman_pool_addr: usize,
    pub huffman_pool_size: usize,
    pub record_size: usize,
    pub total_records: usize,
    pub fields: HashMap<u32, TdbField>,
}

impl TdbTable {
    pub fn field(&self, name: &str) -> Result<&TdbField> {
        let h = tdb_hash(name);
        self.fields
            .get(&h)
            .ok_or_else(|| anyhow!("表 {} 中找不到字段 {}", self.name, name))
    }

    pub fn read_all_rows(&self, p: &GameProcess) -> Result<Vec<u8>> {
        if self.total_records == 0 || self.record_size == 0 {
            return Ok(Vec::new());
        }
        let total_bytes = self.total_records.saturating_mul(self.record_size);
        if total_bytes > 64 * 1024 * 1024 {
            bail!("表 {} 缓冲区过大 ({total_bytes} 字节)，中止读取", self.name);
        }
        let mut buf = vec![0u8; total_bytes + 8];
        p.read_bytes(self.record_buf_addr, &mut buf[..total_bytes])?;
        Ok(buf)
    }

    pub fn read_huffman_pool(&self, p: &GameProcess) -> Vec<u8> {
        if !is_valid_ptr(self.huffman_pool_addr as u64)
            || self.huffman_pool_size == 0
            || self.huffman_pool_size > 32 * 1024 * 1024
        {
            return Vec::new();
        }
        let mut pool = vec![0u8; self.huffman_pool_size];
        if p.read_bytes(self.huffman_pool_addr, &mut pool).is_ok() {
            pool
        } else {
            Vec::new()
        }
    }

    pub fn get_int_local(buf: &[u8], rec_size: usize, row: usize, f: &TdbField) -> i32 {
        if f.bit_depth == 0 || f.bit_depth > 64 {
            return f.min_val;
        }
        let byte_off = ((f.bit_offset >> 3) & 0x1FFF_FFFC) as usize;
        let shift = f.bit_offset - (byte_off as u32) * 8;
        let base = row * rec_size + byte_off;
        if base + 8 > buf.len() {
            return f.min_val;
        }
        let word = u64::from_le_bytes(buf[base..base + 8].try_into().unwrap());
        let raw_mask = if f.bit_depth >= 64 { u64::MAX } else { (1u64 << f.bit_depth) - 1 };
        let raw = (word >> shift) & raw_mask;
        (raw as i32).wrapping_add(f.min_val)
    }

    pub fn get_str_local(buf: &[u8], pool: &[u8], rec_size: usize, row: usize, f: &TdbField) -> String {
        if f.col_type != 0 && !pool.is_empty() {
            // Huffman 压缩字符串字段 (col_type=13) 的 bit_depth 是最大字符串位宽(如 608)，
            // 记录行内实际存放的是位于 byte_off = bit_offset >> 3 处的 u32 池偏移量
            let byte_off = (f.bit_offset >> 3) as usize;
            let base = row * rec_size + byte_off;
            if base + 4 > buf.len() {
                return String::new();
            }
            let off = u32::from_le_bytes(buf[base..base + 4].try_into().unwrap());
            return decode_huffman_string(pool, off as usize);
        }
        let byte_off = (f.bit_offset >> 3) as usize;
        let max_len = (f.bit_depth >> 3) as usize;
        let base = row * rec_size + byte_off;
        if max_len == 0 || base >= buf.len() {
            return String::new();
        }
        let end = (base + max_len).min(buf.len());
        let slice = &buf[base..end];
        let nul = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        String::from_utf8_lossy(&slice[..nul]).trim().to_string()
    }

    pub fn write_int_live(&self, p: &GameProcess, row: usize, field_name: &str, value: i32) -> Result<i32> {
        if row >= self.total_records {
            bail!("行索引越界: {row} >= {}", self.total_records);
        }
        let f = self.field(field_name)?;
        if f.bit_depth == 0 || f.bit_depth > 32 {
            bail!("字段 {field_name} 位宽异常 ({})", f.bit_depth);
        }
        let mut clamped = value.max(f.min_val);
        if f.max_val != 0 {
            clamped = clamped.min(f.max_val);
        }
        let raw = clamped.wrapping_sub(f.min_val) as u32 as u64;
        let byte_off = ((f.bit_offset >> 3) & 0x1FFF_FFFC) as usize;
        let shift = f.bit_offset - (byte_off as u32) * 8;
        let raw_mask = if f.bit_depth >= 64 { u64::MAX } else { (1u64 << f.bit_depth) - 1 };
        let shifted_mask = raw_mask << shift;
        let addr = self.record_buf_addr + row * self.record_size + byte_off;
        let cur: u64 = p.read(addr)?;
        let updated = (cur & !shifted_mask) | ((raw << shift) & shifted_mask);
        p.write::<u64>(addr, updated)?;
        Ok(clamped)
    }

    /// 重建 EA TDB 内存表的红黑树索引 (`raw_table + 0x18`)。
    /// `teamplayerlinks` 带有按 `(teamid 降序, playerid 降序)` 排序的 2 键红黑树索引，
    /// `playerloans` 带有按 `(playerid 降序)` 排序的 1 键红黑树索引；
    /// 直接改写 `record_buf` 中的外键后必须同步重建该红黑树，游戏查询 `WHERE teamid = X` 才会立刻返回新转会球员。
    pub fn rebuild_rb_index(&self, p: &GameProcess, key_fields: &[&str]) -> Result<usize> {
        let idx_ptr: u64 = p.read(self.raw_table_addr + 0x18)?;
        if !is_valid_ptr(idx_ptr) {
            return Ok(0);
        }
        let mut hdr = [0u8; 0x80];
        p.read_bytes(idx_ptr as usize, &mut hdr)?;

        let owner_raw = u64::from_le_bytes(hdr[0x00..0x08].try_into().unwrap());
        if owner_raw as usize != self.raw_table_addr {
            bail!("表 {} 索引头 owner 不匹配 ({owner_raw:#X})", self.name);
        }
        let node_count = u32::from_le_bytes(hdr[0x20..0x24].try_into().unwrap()) as usize;
        let root_ptr = u64::from_le_bytes(hdr[0x30..0x38].try_into().unwrap());
        let pool_base = u64::from_le_bytes(hdr[0x48..0x50].try_into().unwrap());
        let pool_end = u64::from_le_bytes(hdr[0x50..0x58].try_into().unwrap());
        let node_size = u32::from_le_bytes(hdr[0x58..0x5C].try_into().unwrap()) as usize;
        let num_keys = hdr[0x68] as usize;

        if node_count == 0 || !is_valid_ptr(root_ptr) {
            return Ok(0);
        }
        if num_keys == 0 || num_keys > 2 || key_fields.len() < num_keys {
            return Ok(0);
        }
        let min_node_size = 0x20 + num_keys * 8;
        if node_size < min_node_size || node_size > 128 {
            bail!("表 {} 索引节点大小异常 ({node_size})", self.name);
        }
        if !is_valid_ptr(pool_base) || pool_end <= pool_base || (pool_end - pool_base) > 32 * 1024 * 1024 {
            bail!("表 {} 索引节点池范围无效", self.name);
        }

        let f0 = self.field(key_fields[0])?;
        let f1 = if num_keys >= 2 { Some(self.field(key_fields[1])?) } else { None };
        let rows_buf = self.read_all_rows(p)?;

        let pool_len = (pool_end - pool_base) as usize;
        let mut pool = vec![0u8; pool_len];
        p.read_bytes(pool_base as usize, &mut pool)?;

        // DFS 收集当前红黑树中所有活跃节点（绝不触碰空闲链表节点）
        struct LiveNode {
            addr: u64,
            row_idx: u32,
            k0: u32,
            k1: u32,
        }
        let mut nodes: Vec<LiveNode> = Vec::with_capacity(node_count);
        let mut stack: Vec<u64> = Vec::with_capacity(64);
        stack.push(root_ptr);
        while let Some(cur) = stack.pop() {
            if cur < pool_base || cur + (node_size as u64) > pool_end {
                bail!("表 {} 索引节点指针越出池范围 ({cur:#X})", self.name);
            }
            if nodes.len() > node_count {
                bail!("表 {} 索引遍历检测到环路", self.name);
            }
            let off = (cur - pool_base) as usize;
            let left = u64::from_le_bytes(pool[off..off + 8].try_into().unwrap());
            let right = u64::from_le_bytes(pool[off + 8..off + 16].try_into().unwrap());
            let row_idx = u32::from_le_bytes(pool[off + 0x18..off + 0x1C].try_into().unwrap());
            let (k0, k1) = if (row_idx as usize) < self.total_records {
                let v0 = Self::get_int_local(&rows_buf, self.record_size, row_idx as usize, f0)
                    .wrapping_sub(f0.min_val) as u32;
                let v1 = f1
                    .map(|f| {
                        Self::get_int_local(&rows_buf, self.record_size, row_idx as usize, f)
                            .wrapping_sub(f.min_val) as u32
                    })
                    .unwrap_or(0);
                (v0, v1)
            } else {
                let v0 = u32::from_le_bytes(pool[off + 0x20..off + 0x24].try_into().unwrap());
                let v1 = if num_keys >= 2 {
                    u32::from_le_bytes(pool[off + 0x28..off + 0x2C].try_into().unwrap())
                } else {
                    0
                };
                (v0, v1)
            };
            nodes.push(LiveNode { addr: cur, row_idx, k0, k1 });
            if right != 0 {
                stack.push(right);
            }
            if left != 0 {
                stack.push(left);
            }
        }
        if nodes.len() != node_count {
            bail!(
                "表 {} 索引活跃节点数校验不一致 (遍历={}, 表头={})",
                self.name,
                nodes.len(),
                node_count
            );
        }

        // 按 EA TDB 原生降序排序：(key0 DESC, key1 DESC, row_idx ASC)
        nodes.sort_unstable_by(|a, b| {
            b.k0.cmp(&a.k0)
                .then_with(|| b.k1.cmp(&a.k1))
                .then_with(|| a.row_idx.cmp(&b.row_idx))
        });

        // 在原节点地址上原位构造严格满足红黑树全部性质的完全平衡树：
        // 深度 0..max_depth-1 全黑 (color=0)，最底层深度 max_depth (若 >0) 全红 (color=1)
        let max_depth = (usize::BITS - 1 - nodes.len().leading_zeros()) as u32;
        fn build(
            nodes: &[LiveNode],
            lo: usize,
            hi: usize,
            parent: u64,
            depth: u32,
            max_depth: u32,
            num_keys: usize,
            pool_base: u64,
            pool: &mut [u8],
        ) -> u64 {
            if lo >= hi {
                return 0;
            }
            let mid = lo + (hi - lo) / 2;
            let n = &nodes[mid];
            let left = build(nodes, lo, mid, n.addr, depth + 1, max_depth, num_keys, pool_base, pool);
            let right = build(
                nodes,
                mid + 1,
                hi,
                n.addr,
                depth + 1,
                max_depth,
                num_keys,
                pool_base,
                pool,
            );
            let color: u64 = if depth == max_depth && max_depth > 0 { 1 } else { 0 };
            let off = (n.addr - pool_base) as usize;
            pool[off..off + 8].copy_from_slice(&left.to_le_bytes());
            pool[off + 8..off + 16].copy_from_slice(&right.to_le_bytes());
            pool[off + 16..off + 24].copy_from_slice(&(parent | color).to_le_bytes());
            pool[off + 24..off + 28].copy_from_slice(&n.row_idx.to_le_bytes());
            pool[off + 32..off + 36].copy_from_slice(&n.k0.to_le_bytes());
            if num_keys >= 2 {
                pool[off + 40..off + 44].copy_from_slice(&n.k1.to_le_bytes());
            }
            n.addr
        }

        let new_root = build(&nodes, 0, nodes.len(), 0, 0, max_depth, num_keys, pool_base, &mut pool);
        // 一次性写回节点池并更新 root 指针（空闲链表节点保持原样未改动）
        p.write_bytes(pool_base as usize, &pool)?;
        p.write::<u64>(idx_ptr as usize + 0x30, new_root)?;
        Ok(nodes.len())
    }
}

#[allow(dead_code)]
pub struct TdbClient {
    pub fifa_db_addr: usize,
    pub tdb_db_addr: usize,
    pub tdb_storage_addr: usize,
    pub num_tables: usize,
    tables_arr_addr: usize,
}

fn query_service_locator(p: &GameProcess, service_key: u32) -> Option<usize> {
    let mgr_ptr_addr = resolve_service_mgr_ptr(p).unwrap_or(p.module_base + 0xC3B6408);
    let mgr = p.read::<u64>(mgr_ptr_addr).ok()?;
    if !is_valid_ptr(mgr) {
        return None;
    }
    let tbl = mgr as usize + 0x48;
    let bank: u32 = p.read(tbl + 0x32C0).ok()?;
    let keys_addr = if bank == 0 { tbl } else { tbl + 0x1960 };
    let vals_addr = if bank == 0 { tbl + 0x878 } else { tbl + 0x21D8 };
    const CAP: u32 = 0x21D;

    let mut keys_buf = vec![0u8; CAP as usize * 4];
    p.read_bytes(keys_addr, &mut keys_buf).ok()?;
    for probe in 0..CAP {
        let slot = (service_key.wrapping_add(probe) % CAP) as usize;
        let k = u32::from_le_bytes(keys_buf[slot * 4..slot * 4 + 4].try_into().ok()?);
        if k == service_key {
            let svc = p.read::<u64>(vals_addr + slot * 8).ok()?;
            return is_valid_ptr(svc).then_some(svc as usize);
        }
        if k == 0 {
            break;
        }
    }
    None
}

fn query_fifa_db_via_service_locator(p: &GameProcess) -> Option<u64> {
    const DB_KEY: u32 = 0x0AE9_32D0;
    let svc = query_service_locator(p, DB_KEY)?;
    let obj = svc.checked_sub(8)?;
    let fifa_db = p.read::<u64>(obj + 0x20).ok()?;
    is_valid_ptr(fifa_db).then_some(fifa_db)
}

/// 读写当前已加载生涯存档的 `CareerConfig->MAX_SQUAD_SIZE` (hub[0x32] @ +0x658 -> +0x58, 默认 52)
/// 返回写入前的原始值 (None 表示尚未进入生涯存档)
pub fn set_live_career_max_squad_size(p: &GameProcess, max_size: i32) -> Option<i32> {
    const CAREER_HUB_KEY: u32 = 0x1DE0_76A5;
    let svc = query_service_locator(p, CAREER_HUB_KEY)?;
    let hub: u64 = p.read(svc + 0x18).ok()?;
    if !is_valid_ptr(hub) {
        return None;
    }
    let cc = CareerLiveManagers::get_mgr(p, hub as usize, 0x32)?;
    let old = p.read::<i32>(cc + 0x58).ok()?;
    if !(18..=500).contains(&old) {
        return None;
    }
    p.write::<i32>(cc + 0x58, max_size).ok()?;
    Some(old)
}

/// 读写当前已加载生涯存档的 `CoachManager` 教练槽位上限 (hub[0x1B] @ +0x378 -> +0x58 & +0x660)
/// 返回写入前的 `(old_max_slots, old_current_slots)`
pub fn set_live_coach_slots(p: &GameProcess, max_slots: i32, cur_slots: i32) -> Option<(i32, i32)> {
    const CAREER_HUB_KEY: u32 = 0x1DE0_76A5;
    let svc = query_service_locator(p, CAREER_HUB_KEY)?;
    let hub: u64 = p.read(svc + 0x18).ok()?;
    if !is_valid_ptr(hub) {
        return None;
    }
    let cm = CareerLiveManagers::get_mgr(p, hub as usize, 0x1B)?;
    let old_max = p.read::<i32>(cm + 0x58).ok()?;
    let old_cur = p.read::<i32>(cm + 0x660).ok()?;
    if !(1..=200).contains(&old_max) || !(1..=200).contains(&old_cur) {
        return None;
    }
    p.write::<i32>(cm + 0x58, max_slots).ok()?;
    p.write::<i32>(cm + 0x660, cur_slots).ok()?;
    Some((old_max, old_cur))
}

/// 将当前生涯存档教练市场中全部待雇佣教练 (CoachManager+0x418..+0x420, stride 0x80) 立刻提升为全 4 部门 5★ + 战术专家
/// 返回成功升级的教练人数
pub fn upgrade_live_coach_market_5star(p: &GameProcess) -> Option<usize> {
    const CAREER_HUB_KEY: u32 = 0x1DE0_76A5;
    let svc = query_service_locator(p, CAREER_HUB_KEY)?;
    let hub: u64 = p.read(svc + 0x18).ok()?;
    if !is_valid_ptr(hub) {
        return None;
    }
    let cm = CareerLiveManagers::get_mgr(p, hub as usize, 0x1B)?;
    let beg = p.read::<u64>(cm + 0x418).ok()?;
    let end = p.read::<u64>(cm + 0x420).ok()?;
    if !is_valid_ptr(beg) || end <= beg || (end - beg) % 0x80 != 0 || (end - beg) > 200 * 0x80 {
        return Some(0);
    }
    let count = ((end - beg) / 0x80) as usize;
    let mut upgraded = 0usize;
    for i in 0..count {
        let ca = beg as usize + i * 0x80;
        let ok = p.write::<i32>(ca + 0x70, 5).is_ok()
            && p.write::<i32>(ca + 0x74, 5).is_ok()
            && p.write::<i32>(ca + 0x78, 5).is_ok()
            && p.write::<i32>(ca + 0x7C, 5).is_ok();
        if ok {
            upgraded += 1;
            if let (Ok(tb), Ok(te)) = (p.read::<u64>(ca + 0x50), p.read::<u64>(ca + 0x58)) {
                if is_valid_ptr(tb) && te > tb && (te - tb) <= 64 {
                    let entries = ((te - tb) / 4) as usize;
                    for k in 0..entries {
                        let ea = tb as usize + k * 4;
                        let _ = p.write::<u8>(ea + 1, 3); // Expert
                        let _ = p.write::<u8>(ea + 3, 99); // XP 99
                    }
                }
            }
        }
    }
    Some(upgraded)
}

/// 生涯模式实时 C++ 管理器句柄 (通过 ServiceLocator key=0x1DE076A5 -> hub = *(svc+0x18) 定位)
/// 负责直接读写 FC27 生涯模式内存中真正生效的状态(Form)、比赛经验值(MatchActiveXp)、士气(Morale)、
/// 球队出场时间定位(SquadRole)、体能/伤病(Fitness)和停赛/黄牌(Suspension)
struct CareerLiveManagers {
    fitness_mgr: Option<usize>,    // hub[0x2D] (arr @ +0x5B8)
    form_mgr: Option<usize>,       // hub[0x50] (arr @ +0xA18)
    growth_mgr: Option<usize>,     // hub[0x51] (arr @ +0xA38) — PlayerGrowthManager (mMatchActiveXp @ +0x658)
    morale_mgr: Option<usize>,     // hub[0x53] (arr @ +0xA78)
    squad_role_mgr: Option<usize>, // hub[0x57] (arr @ +0xAF8) — SquadRoleManager (entry stride 8: pid, role 1..5)
    suspension_mgr: Option<usize>, // hub[0x72] (arr @ +0xE58)
    dom_mgr: Option<usize>,        // hub[0x94] (arr @ +0x1298) — DynamicOverallManager
}

/// 生涯模式球队出场时间定位枚举 (SquadRoleManager: 1=关键..5=新星)
pub const SQUAD_ROLE_OPTIONS: [(u8, &str); 5] = [
    (1, "关键"),
    (2, "重要"),
    (3, "轮换"),
    (4, "偶尔"),
    (5, "新星"),
];

pub fn squad_role_name(role: u8) -> &'static str {
    SQUAD_ROLE_OPTIONS
        .iter()
        .find(|&&(id, _)| id == role)
        .map(|&(_, name)| name)
        .unwrap_or("未知")
}

/// 生涯模式 7 项独立士气维度（对应 PlayerMoraleManager 的 7 个独立结算点与实时字段）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoralePillar {
    TeamPerf = 0,     // +0x18 球队表现 (i32)
    PlayerPerf = 1,   // +0x1C 个人表现 (i32)
    ContractWage = 2, // +0x20 合同薪资 (i32)
    ContractLen = 3,  // +0x24 合同年限 (i32)
    SquadRole = 4,    // +0x38 球队角色 (f32)
    PlayTime = 5,     // +0x30 出场时间 (f32)
    Overall = 6,      // +0x2C 综合士气 (i32，汇总决定球队总士气)
}

pub const ALL_MORALE_PILLARS: [MoralePillar; 7] = [
    MoralePillar::TeamPerf,
    MoralePillar::PlayerPerf,
    MoralePillar::ContractWage,
    MoralePillar::ContractLen,
    MoralePillar::SquadRole,
    MoralePillar::PlayTime,
    MoralePillar::Overall,
];

impl MoralePillar {
    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::TeamPerf => "球队表现",
            Self::PlayerPerf => "个人表现",
            Self::ContractWage => "合同薪资",
            Self::ContractLen => "合同年限",
            Self::SquadRole => "球队角色",
            Self::PlayTime => "出场时间",
            Self::Overall => "综合士气",
        }
    }

    pub const fn desc(self) -> &'static str {
        match self {
            Self::TeamPerf => "近期战绩与排名满意度",
            Self::PlayerPerf => "个人赛后评分满意度",
            Self::ContractWage => "当前周薪待遇满意度",
            Self::ContractLen => "合同剩余年限满意度",
            Self::SquadRole => "球队角色定位契合度",
            Self::PlayTime => "实际出场时间满意度",
            Self::Overall => "最终总士气(决定球队士气)",
        }
    }
}

/// 单个球员实时 7 项士气快照 (顺序与 ALL_MORALE_PILLARS 一一对应)
#[derive(Debug, Clone, Copy)]
pub struct PlayerMoraleSnapshot {
    pub values: [f32; 7],
}

/// 当前生涯全队实时 7 项士气汇总 (均值 / 最低 / 最高)
#[derive(Debug, Clone, Copy)]
pub struct SquadMoraleSummary {
    pub player_count: usize,
    pub avg: [f32; 7],
    pub min: [f32; 7],
    pub max: [f32; 7],
}

fn decode_pmm_entry_7(entry: &[u8]) -> [f32; 7] {
    let i32_at = |off: usize| i32::from_le_bytes(entry[off..off + 4].try_into().unwrap()) as f32;
    let f32_at = |off: usize| f32::from_le_bytes(entry[off..off + 4].try_into().unwrap());
    [
        i32_at(0x18), // 0: 球队表现
        i32_at(0x1C), // 1: 个人表现
        i32_at(0x20), // 2: 合同薪资
        i32_at(0x24), // 3: 合同年限
        f32_at(0x38), // 4: 球队角色
        f32_at(0x30), // 5: 出场时间
        i32_at(0x2C), // 6: 综合士气
    ]
}

/// 读取当前生涯全队 7 项实时士气统计 (均值 / 最低 / 最高)
pub fn read_live_squad_morale(p: &GameProcess) -> Option<SquadMoraleSummary> {
    let cm = CareerLiveManagers::resolve(p)?;
    let pmm = cm.morale_mgr?;
    let beg = p.read::<u64>(pmm + 0x528).ok()?;
    let end = p.read::<u64>(pmm + 0x530).ok()?;
    if !is_valid_ptr(beg) || end <= beg || (end - beg) > 256 * 0x60 {
        return None;
    }
    let n = ((end - beg) as usize) / 0x60;
    if n == 0 {
        return None;
    }
    let mut raw = vec![0u8; n * 0x60];
    p.read_bytes(beg as usize, &mut raw).ok()?;
    let mut sum = [0.0f64; 7];
    let mut min_v = [f32::INFINITY; 7];
    let mut max_v = [f32::NEG_INFINITY; 7];
    let mut cnt = 0usize;
    for i in 0..n {
        let e = &raw[i * 0x60..(i + 1) * 0x60];
        let pid = i32::from_le_bytes(e[0..4].try_into().unwrap());
        if pid <= 0 {
            continue;
        }
        let vals = decode_pmm_entry_7(e);
        for k in 0..7 {
            let v = vals[k].clamp(0.0, 120.0);
            sum[k] += v as f64;
            if v < min_v[k] {
                min_v[k] = v;
            }
            if v > max_v[k] {
                max_v[k] = v;
            }
        }
        cnt += 1;
    }
    if cnt == 0 {
        return None;
    }
    let mut avg = [0.0f32; 7];
    for k in 0..7 {
        avg[k] = (sum[k] / cnt as f64) as f32;
    }
    Some(SquadMoraleSummary {
        player_count: cnt,
        avg,
        min: min_v,
        max: max_v,
    })
}

/// 读取单个球员当前的 7 项实时士气值
pub fn read_live_player_morale(p: &GameProcess, player_id: u32) -> Option<PlayerMoraleSnapshot> {
    let cm = CareerLiveManagers::resolve(p)?;
    let pmm = cm.morale_mgr?;
    let beg = p.read::<u64>(pmm + 0x528).ok()?;
    let end = p.read::<u64>(pmm + 0x530).ok()?;
    if !is_valid_ptr(beg) || end <= beg || (end - beg) > 256 * 0x60 {
        return None;
    }
    let n = ((end - beg) as usize) / 0x60;
    let mut raw = vec![0u8; n * 0x60];
    p.read_bytes(beg as usize, &mut raw).ok()?;
    for i in 0..n {
        let e = &raw[i * 0x60..(i + 1) * 0x60];
        let pid = i32::from_le_bytes(e[0..4].try_into().unwrap());
        if pid > 0 && pid as u32 == player_id {
            return Some(PlayerMoraleSnapshot {
                values: decode_pmm_entry_7(e),
            });
        }
    }
    None
}

/// 独立写入某一项（或全部 7 项）实时士气值到 PlayerMoraleManager，并自动同步派生汇总字段与动态总评缓存
/// - `target_pid = None`: 全队；`Some(pid)`: 单名球员
/// - `pillar = None`: 全部 7 项同时写入；`Some(p)`: 仅写入指定单项
/// - `value`: 目标士气值 (`0..=100`，推荐 92 命中全 5 种性格最高档「非常满意」)
pub fn set_live_morale_pillar(
    p: &GameProcess,
    target_pid: Option<u32>,
    pillar: Option<MoralePillar>,
    value: i32,
) -> Result<usize> {
    let cm = CareerLiveManagers::resolve(p)
        .ok_or_else(|| anyhow!("未检测到生涯模式实时管理器（请先载入生涯存档）"))?;
    let pmm = cm
        .morale_mgr
        .ok_or_else(|| anyhow!("未检测到生涯士气管理器 (PlayerMoraleManager)"))?;
    let beg = p.read::<u64>(pmm + 0x528).unwrap_or(0);
    let end = p.read::<u64>(pmm + 0x530).unwrap_or(0);
    if !is_valid_ptr(beg) || end <= beg || (end - beg) > 256 * 0x60 {
        bail!("当前生涯士气列表为空，请先载入生涯存档");
    }

    let val = value.clamp(0, 100);
    let val_f = val as f32;

    // 读取游戏内合同/出场时间组合权重，用于精确更新派生汇总字段 +0x28 与 +0x34
    let (cw1, cw2) = match (p.read::<i32>(pmm + 0x3A4), p.read::<i32>(pmm + 0x3A8)) {
        (Ok(a), Ok(b)) if a >= 0 && b >= 0 && a + b == 100 => (a, b),
        _ => (75, 25),
    };
    let (pw1, pw2) = match (p.read::<i32>(pmm + 0x1FC), p.read::<i32>(pmm + 0x200)) {
        (Ok(a), Ok(b)) if a >= 0 && b >= 0 && a + b == 100 => (a as f32, b as f32),
        _ => (40.0, 60.0),
    };

    let n = ((end - beg) as usize) / 0x60;
    let mut updated = 0usize;
    for i in 0..n {
        let addr = beg as usize + i * 0x60;
        let pid = p.read::<i32>(addr).unwrap_or(-1);
        if pid <= 0 {
            continue;
        }
        if target_pid.is_some_and(|want| want != pid as u32) {
            continue;
        }
        let ok = match pillar {
            None => {
                let mut all_ok = true;
                for off in [0x18usize, 0x1C, 0x20, 0x24, 0x28, 0x2C, 0x34] {
                    all_ok &= p.write::<i32>(addr + off, val).is_ok();
                }
                all_ok &= p.write::<f32>(addr + 0x30, val_f).is_ok();
                all_ok &= p.write::<f32>(addr + 0x38, val_f).is_ok();
                all_ok
            }
            Some(MoralePillar::TeamPerf) => p.write::<i32>(addr + 0x18, val).is_ok(),
            Some(MoralePillar::PlayerPerf) => p.write::<i32>(addr + 0x1C, val).is_ok(),
            Some(MoralePillar::ContractWage) => {
                let ok1 = p.write::<i32>(addr + 0x20, val).is_ok();
                let cur_len = p.read::<i32>(addr + 0x24).unwrap_or(val);
                let comb = ((val * cw1 + cur_len * cw2) / 100).clamp(0, 120);
                let _ = p.write::<i32>(addr + 0x28, comb);
                ok1
            }
            Some(MoralePillar::ContractLen) => {
                let ok1 = p.write::<i32>(addr + 0x24, val).is_ok();
                let cur_wage = p.read::<i32>(addr + 0x20).unwrap_or(val);
                let comb = ((cur_wage * cw1 + val * cw2) / 100).clamp(0, 120);
                let _ = p.write::<i32>(addr + 0x28, comb);
                ok1
            }
            Some(MoralePillar::SquadRole) => {
                let ok1 = p.write::<f32>(addr + 0x38, val_f).is_ok();
                let cur_pt = p.read::<f32>(addr + 0x30).unwrap_or(val_f);
                let comb = ((val_f * pw1 + cur_pt * pw2) / 100.0).round().clamp(0.0, 120.0) as i32;
                let _ = p.write::<i32>(addr + 0x34, comb);
                ok1
            }
            Some(MoralePillar::PlayTime) => {
                let ok1 = p.write::<f32>(addr + 0x30, val_f).is_ok();
                let cur_role = p.read::<f32>(addr + 0x38).unwrap_or(val_f);
                let comb = ((cur_role * pw1 + val_f * pw2) / 100.0).round().clamp(0.0, 120.0) as i32;
                let _ = p.write::<i32>(addr + 0x34, comb);
                ok1
            }
            Some(MoralePillar::Overall) => p.write::<i32>(addr + 0x2C, val).is_ok(),
        };
        if ok {
            updated += 1;
        }
    }

    if updated > 0 {
        let _ = CareerLiveManagers::trigger_dom_refresh(p);
    }
    Ok(updated)
}

/// 从生涯实时 SquadRoleManager (hub[0x57]) 读取单个球员当前的出场时间定位 (1..=5)
pub fn read_live_squad_role(p: &GameProcess, player_id: u32) -> Option<u8> {
    let cm = CareerLiveManagers::resolve(p)?;
    let srm = cm.squad_role_mgr?;
    let beg = p.read::<u64>(srm + 0x18).ok()?;
    let end = p.read::<u64>(srm + 0x20).ok()?;
    if !is_valid_ptr(beg) || end <= beg || (end - beg) > 256 * 8 {
        return None;
    }
    let n = ((end - beg) as usize) / 8;
    let mut buf = vec![0u8; n * 8];
    p.read_bytes(beg as usize, &mut buf).ok()?;
    for i in 0..n {
        let off = i * 8;
        let pid = i32::from_le_bytes(buf[off..off + 4].try_into().unwrap());
        if pid > 0 && pid as u32 == player_id {
            let role = buf[off + 4];
            if (1..=5).contains(&role) {
                return Some(role);
            }
        }
    }
    None
}

/// 修改生涯模式实时球队出场时间定位 (SquadRoleManager) 并可选同步拉满出场时间满意度 (PlayerMoraleManager)
/// - `target_pid = None`: 批量修改当前生涯执教球队全部球员；`Some(pid)`: 仅修改指定球员
/// - `role_1_to_5`: 若为 `Some(1..=5)`，写入对应定位 (1=关键, 2=重要, 3=轮换, 4=偶尔, 5=新星)
/// - `boost_playtime_happy`: 若为 `true`，立刻将出场时间满意度拉满至 92 (非常满意) 并触发动态总评缓存刷新
/// 返回 `(role_updated, morale_updated)`
pub fn set_live_squad_role_and_playtime(
    p: &GameProcess,
    target_pid: Option<u32>,
    role_1_to_5: Option<u8>,
    boost_playtime_happy: bool,
) -> Result<(usize, usize)> {
    let cm = CareerLiveManagers::resolve(p)
        .ok_or_else(|| anyhow!("未检测到生涯模式实时管理器（请先载入生涯存档）"))?;
    let mut role_cnt = 0usize;
    let mut morale_cnt = 0usize;

    if let Some(role) = role_1_to_5 {
        if !(1..=5).contains(&role) {
            bail!("无效的出场时间定位编号: {role} (有效范围 1..5)");
        }
        if let Some(srm) = cm.squad_role_mgr {
            let beg = p.read::<u64>(srm + 0x18).unwrap_or(0);
            let end = p.read::<u64>(srm + 0x20).unwrap_or(0);
            if is_valid_ptr(beg) && end > beg && (end - beg) <= 256 * 8 {
                let n = ((end - beg) as usize) / 8;
                for i in 0..n {
                    let addr = beg as usize + i * 8;
                    let pid = p.read::<i32>(addr).unwrap_or(-1);
                    if pid <= 0 {
                        continue;
                    }
                    if target_pid.is_some_and(|want| want != pid as u32) {
                        continue;
                    }
                    if p.write::<u8>(addr + 0x04, role).is_ok() {
                        // 清除合同强承诺标记与待处理标记，避免额外违约不满惩罚
                        let _ = p.write::<u8>(addr + 0x05, 0);
                        let _ = p.write::<u8>(addr + 0x06, 0);
                        role_cnt += 1;
                    }
                }
            }
        }
    }

    if boost_playtime_happy {
        if let Some(pmm) = cm.morale_mgr {
            let beg = p.read::<u64>(pmm + 0x528).unwrap_or(0);
            let end = p.read::<u64>(pmm + 0x530).unwrap_or(0);
            if is_valid_ptr(beg) && end > beg && (end - beg) <= 256 * 0x60 {
                let n = ((end - beg) as usize) / 0x60;
                for i in 0..n {
                    let addr = beg as usize + i * 0x60;
                    let pid = p.read::<i32>(addr).unwrap_or(-1);
                    if pid <= 0 {
                        continue;
                    }
                    if target_pid.is_some_and(|want| want != pid as u32) {
                        continue;
                    }
                    // 全部 4 维士气 (+18 球队表现 / +1C 个人表现 / +20 薪资 / +24 年限 / +28 综合合同 / +30/+34/+38 出场时间)
                    // 以及 +2C 综合士气 (球队总士气计算源头) 全部拉满至 92 (非常满意 Tier 4)
                    let mut ok = true;
                    for off in [0x18usize, 0x1C, 0x20, 0x24, 0x28, 0x2C, 0x34] {
                        ok &= p.write::<i32>(addr + off, 92).is_ok();
                    }
                    ok &= p.write::<f32>(addr + 0x30, 92.0).is_ok();
                    ok &= p.write::<f32>(addr + 0x38, 92.0).is_ok();
                    if ok {
                        morale_cnt += 1;
                    }
                }
            }
        }
        if morale_cnt > 0 {
            let _ = CareerLiveManagers::trigger_dom_refresh(p);
        }
    }

    Ok((role_cnt, morale_cnt))
}

/// 将当前生涯全队实时比赛状态 (PlayerFormManager) 立即拉满至最高档 Tier 5 (火热 / +2 总评)，
/// 并同步刷新 DynamicOverallManager 动态总评缓存，让球队中心/球队管理立刻显示 +2 总评
pub fn set_live_squad_form_max(p: &GameProcess) -> Result<usize> {
    let cm = CareerLiveManagers::resolve(p)
        .ok_or_else(|| anyhow!("未检测到生涯模式实时管理器（请先载入生涯存档）"))?;
    let pfm = cm
        .form_mgr
        .ok_or_else(|| anyhow!("未检测到生涯比赛状态管理器 (PlayerFormManager)"))?;
    let node = p.read::<u64>(pfm + 0x1C0).unwrap_or(0);
    if !is_valid_ptr(node) {
        bail!("当前生涯状态列表尚未初始化，请先载入生涯存档");
    }
    let beg = p.read::<u64>(node as usize + 0x08).unwrap_or(0);
    let end = p.read::<u64>(node as usize + 0x10).unwrap_or(0);
    if !is_valid_ptr(beg) || end <= beg || (end - beg) > 256 * 0x78 {
        bail!("当前生涯状态列表为空，请先载入生涯存档");
    }
    let n = ((end - beg) as usize) / 0x78;
    let mut updated = 0usize;
    for i in 0..n {
        let addr = beg as usize + i * 0x78;
        let pid = p.read::<i32>(addr).unwrap_or(-1);
        if pid <= 0 {
            continue;
        }
        if p.write::<i32>(addr + 0x04, 100).is_ok() {
            let _ = p.write::<u8>(addr + 0x08, 5);
            for r in 0..10usize {
                let _ = p.write::<f32>(addr + 0x0C + r * 4, 10.0);
            }
            let cur_s = p.read::<u16>(addr + 0x58).unwrap_or(0);
            if cur_s < 100 {
                let _ = p.write::<u16>(addr + 0x58, 100);
            }
            updated += 1;
        }
    }
    if updated > 0 {
        let _ = CareerLiveManagers::trigger_dom_refresh(p);
    }
    Ok(updated)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DomRefreshState {
    RefreshedNow,
    ArmedPendingUi,
    NotTriggered,
}

impl CareerLiveManagers {
    fn get_mgr(p: &GameProcess, hub: usize, id: usize) -> Option<usize> {
        let cnt: u32 = p.read(hub + id * 0x20 + 0x10).ok()?;
        if cnt == 0 || cnt > 16 {
            return None;
        }
        let arr: u64 = p.read(hub + id * 0x20 + 0x18).ok()?;
        if !is_valid_ptr(arr) {
            return None;
        }
        let obj: u64 = p.read(arr as usize).ok()?;
        is_valid_ptr(obj).then_some(obj as usize)
    }

    fn resolve(p: &GameProcess) -> Option<Self> {
        const CAREER_HUB_KEY: u32 = 0x1DE0_76A5;
        let svc = query_service_locator(p, CAREER_HUB_KEY)?;
        let hub: u64 = p.read(svc + 0x18).ok()?;
        if !is_valid_ptr(hub) {
            return None;
        }
        let hub = hub as usize;
        Some(Self {
            fitness_mgr: Self::get_mgr(p, hub, 0x2D),
            form_mgr: Self::get_mgr(p, hub, 0x50),
            growth_mgr: Self::get_mgr(p, hub, 0x51),
            morale_mgr: Self::get_mgr(p, hub, 0x53),
            squad_role_mgr: Self::get_mgr(p, hub, 0x57),
            suspension_mgr: Self::get_mgr(p, hub, 0x72),
            dom_mgr: Self::get_mgr(p, hub, 0x94),
        })
    }

    /// 直接从实时生涯管理器 (PlayerFormManager+0x1C0 / PlayerMoraleManager+0x518) 读取当前玩家执教球队 ID
    fn live_career_team_id(&self, p: &GameProcess) -> Option<i32> {
        if let Some(pfm) = self.form_mgr {
            if let Ok(node) = p.read::<u64>(pfm + 0x1C0) {
                if is_valid_ptr(node) {
                    let tid = p.read::<i32>(node as usize).unwrap_or(0);
                    if tid > 0 && tid < 10_000_000 {
                        return Some(tid);
                    }
                }
            }
        }
        if let Some(pmm) = self.morale_mgr {
            let tid = p.read::<i32>(pmm + 0x518).unwrap_or(0);
            if tid > 0 && tid < 10_000_000 {
                return Some(tid);
            }
        }
        None
    }

    /// 立刻同步修改 DynamicOverallManager 缓存哈希表 (DOM+0x20) 中的动态状态/士气总评增量，
    /// 保证在游戏主线程重算 RefreshUserSquad 之前，球队中心/球队管理读到的缓存增量已立即刷新
    fn patch_live_dom_cache(
        &self,
        p: &GameProcess,
        target_pid: Option<u32>,
        form_delta: i8,
        morale_delta: i8,
    ) -> usize {
        let Some(dom) = self.dom_mgr else { return 0 };
        let buckets = p.read::<u64>(dom + 0x20).unwrap_or(0);
        let nb = p.read::<u32>(dom + 0x28).unwrap_or(0) as usize;
        if !is_valid_ptr(buckets) || nb == 0 || nb > 512 {
            return 0;
        }
        let sentinel = p.read::<u64>(buckets as usize + nb * 8).unwrap_or(0);
        let mut updated = 0usize;
        for i in 0..nb {
            let mut nd = p.read::<u64>(buckets as usize + i * 8).unwrap_or(0);
            let mut guard = 0usize;
            while is_valid_ptr(nd) && nd != sentinel && guard < 64 {
                guard += 1;
                let a = nd as usize;
                let pid = p.read::<i32>(a).unwrap_or(-1);
                if pid > 0 && target_pid.is_none_or(|want| want == pid as u32) {
                    let base_ovr = p.read::<i32>(a + 0x08).unwrap_or(0);
                    if (1..=99).contains(&base_ovr) {
                        let room = (99 - base_ovr).max(0);
                        let df = if form_delta > 0 {
                            (form_delta as i32).min(room) as i8
                        } else {
                            form_delta
                        };
                        let room_after = (room - (df as i32).max(0)).max(0);
                        let dm = if morale_delta > 0 {
                            (morale_delta as i32).min(room_after) as i8
                        } else {
                            morale_delta
                        };
                        if p.write::<i8>(a + 0x0C, df).is_ok() && p.write::<i8>(a + 0x0E, dm).is_ok() {
                            updated += 1;
                        }
                    }
                }
                nd = p.read::<u64>(a + 0xA8).unwrap_or(0);
            }
        }
        updated
    }

    /// 构造在游戏主线程执行一次 DynamicOverallManager::RefreshUserSquad(DOM, 0) 的安全汇编桩
    fn build_dom_refresh_stub(
        stub_addr: usize,
        flag_addr: usize,
        done_addr: usize,
        update_addr: usize,
        stolen: &[u8],
        ret_addr: usize,
    ) -> Option<Vec<u8>> {
        let rel = |next_ip: usize, target: usize| -> Option<[u8; 4]> {
            let d = target as i64 - next_ip as i64;
            i32::try_from(d).ok().map(|v| v.to_le_bytes())
        };
        let mut c = Vec::with_capacity(0x70);
        // cmp dword ptr [rip + disp32], 0  (无锁快路径，平时零总线锁开销)
        let d_cmp = rel(stub_addr + c.len() + 7, flag_addr)?;
        c.extend_from_slice(&[0x83, 0x3D]);
        c.extend_from_slice(&d_cmp);
        c.push(0x00);
        // je .skip
        let jz1 = c.len();
        c.extend_from_slice(&[0x74, 0x00]);
        // xor r10d, r10d
        c.extend_from_slice(&[0x45, 0x31, 0xD2]);
        // lock xchg dword ptr [rip + disp32], r10d (原子抢占并清零，防止重入递归)
        let d_xchg = rel(stub_addr + c.len() + 8, flag_addr)?;
        c.extend_from_slice(&[0xF0, 0x44, 0x87, 0x15]);
        c.extend_from_slice(&d_xchg);
        // test r10d, r10d
        c.extend_from_slice(&[0x45, 0x85, 0xD2]);
        // je .skip
        let jz2 = c.len();
        c.extend_from_slice(&[0x74, 0x00]);
        // 保存原函数前 4 个寄存器参数 + 保持 16 字节栈对齐 + 0x20 shadow space
        c.extend_from_slice(&[0x48, 0x83, 0xEC, 0x48]);
        c.extend_from_slice(&[0x48, 0x89, 0x4C, 0x24, 0x20]); // mov [rsp+0x20], rcx
        c.extend_from_slice(&[0x48, 0x89, 0x54, 0x24, 0x28]); // mov [rsp+0x28], rdx
        c.extend_from_slice(&[0x4C, 0x89, 0x44, 0x24, 0x30]); // mov [rsp+0x30], r8
        c.extend_from_slice(&[0x4C, 0x89, 0x4C, 0x24, 0x38]); // mov [rsp+0x38], r9
        c.extend_from_slice(&[0x31, 0xD2]); // xor edx, edx (dl=0: 俱乐部一线队)
        // call DynamicOverallManager::RefreshUserSquad (0x7C1753C)
        let d_call = rel(stub_addr + c.len() + 5, update_addr)?;
        c.push(0xE8);
        c.extend_from_slice(&d_call);
        // lock inc dword ptr [rip + disp32] (done_count++)
        let d_inc = rel(stub_addr + c.len() + 7, done_addr)?;
        c.extend_from_slice(&[0xF0, 0xFF, 0x05]);
        c.extend_from_slice(&d_inc);
        // 恢复原函数参数与栈指针
        c.extend_from_slice(&[0x48, 0x8B, 0x4C, 0x24, 0x20]);
        c.extend_from_slice(&[0x48, 0x8B, 0x54, 0x24, 0x28]);
        c.extend_from_slice(&[0x4C, 0x8B, 0x44, 0x24, 0x30]);
        c.extend_from_slice(&[0x4C, 0x8B, 0x4C, 0x24, 0x38]);
        c.extend_from_slice(&[0x48, 0x83, 0xC4, 0x48]);
        // .skip: 执行被替换的原指令并跳回
        let skip = c.len();
        c[jz1 + 1] = i8::try_from(skip as isize - (jz1 as isize + 2)).ok()? as u8;
        c[jz2 + 1] = i8::try_from(skip as isize - (jz2 as isize + 2)).ok()? as u8;
        c.extend_from_slice(stolen);
        let d_jmp = rel(stub_addr + c.len() + 5, ret_addr)?;
        c.push(0xE9);
        c.extend_from_slice(&d_jmp);
        Some(c)
    }

    /// 在游戏主线程触发一次 DynamicOverallManager 缓存重算 (立即刷新绿色上升箭头与动态能力加成)
    fn trigger_dom_refresh(p: &GameProcess) -> DomRefreshState {
        const DOM_GET_OVR_RVA: usize = 0x7C20_D84;
        const DOM_GET_ATTR_RVA: usize = 0x7C1F_5E0;
        const DOM_FIND_CACHE_RVA: usize = 0x7C20_A50;
        const DOM_UPDATE_RVA: usize = 0x7C17_53C;
        const CAVE_RVA: usize = 0x8C36_600;
        const ORIG_OVR_5: [u8; 5] = [0x48, 0x89, 0x5C, 0x24, 0x08];
        const ORIG_ATTR_7: [u8; 7] = [0x48, 0x8B, 0xC4, 0x48, 0x89, 0x58, 0x08];
        const ORIG_FIND_5: [u8; 5] = [0x48, 0x89, 0x5C, 0x24, 0x08];

        let cave_addr = p.module_base + CAVE_RVA;
        let stub1_addr = cave_addr;
        let flag_addr = cave_addr + 0x80;
        let done_addr = cave_addr + 0x84;
        let stub2_addr = cave_addr + 0xA0;
        let stub3_addr = cave_addr + 0x110;

        // 快路径优先校验已知 RVA (毫秒级，避免每次重复全段扫描 150MB)，不匹配时再回退 AOB 扫描
        let rva_ovr = p.module_base + DOM_GET_OVR_RVA;
        let rva_attr = p.module_base + DOM_GET_ATTR_RVA;
        let rva_find = p.module_base + DOM_FIND_CACHE_RVA;
        let rva_update = p.module_base + DOM_UPDATE_RVA;

        let check_head = |addr: usize, orig: &[u8]| -> bool {
            let mut b = vec![0u8; orig.len()];
            p.read_bytes(addr, &mut b).is_ok() && (b.as_slice() == orig || b[0] == 0xE9)
        };

        let dom_get_ovr = if check_head(rva_ovr, &ORIG_OVR_5) {
            rva_ovr
        } else {
            p.aob_scan_all("48 89 5C 24 08 89 54 24 10 55 56 57 41 54 41 55 41 56 41 57 48 8D 6C 24 E9 48 81 EC D0 00 00 00")
                .ok()
                .and_then(|v| (v.len() == 1).then(|| v[0]))
                .unwrap_or(rva_ovr)
        };
        let dom_get_attr = if check_head(rva_attr, &ORIG_ATTR_7) {
            rva_attr
        } else {
            p.aob_scan_all("48 8B C4 48 89 58 08 48 89 68 10 48 89 70 18 48 89 78 20 41 56 48 83 EC 50 49 63 F0 41 8A")
                .ok()
                .and_then(|v| (v.len() == 1).then(|| v[0]))
                .unwrap_or(rva_attr)
        };
        let dom_find_cache = if check_head(rva_find, &ORIG_FIND_5) {
            rva_find
        } else {
            p.aob_scan_all("48 89 5C 24 08 57 48 83 EC 20 48 63 DA 48 8B F9 8B D3 E8 F9 00 00 00")
                .ok()
                .and_then(|v| (v.len() == 1).then(|| v[0]))
                .unwrap_or(rva_find)
        };
        let mut upd_check = [0u8; 6];
        let dom_update = if p.read_bytes(rva_update + 0x23, &mut upd_check).is_ok()
            && upd_check == [0x4C, 0x8B, 0xF9, 0x44, 0x8A, 0xDA]
        {
            rva_update
        } else {
            p.aob_scan_all("4C 8B F9 44 8A DA 48 8B 49 08 48 8B 81 38 10 00 00 4C 8B 00 41 80 78 2C")
                .ok()
                .and_then(|v| (v.len() == 1).then(|| v[0].saturating_sub(0x23)))
                .unwrap_or(rva_update)
        };

        let mut cur_ovr = [0u8; 5];
        let mut cur_attr = [0u8; 7];
        let mut cur_find = [0u8; 5];
        if p.read_bytes(dom_get_ovr, &mut cur_ovr).is_err()
            || p.read_bytes(dom_get_attr, &mut cur_attr).is_err()
            || p.read_bytes(dom_find_cache, &mut cur_find).is_err()
        {
            return DomRefreshState::NotTriggered;
        }
        let Ok(rel_ovr) = i32::try_from(stub1_addr as i64 - (dom_get_ovr as i64 + 5)) else {
            return DomRefreshState::NotTriggered;
        };
        let Ok(rel_attr) = i32::try_from(stub2_addr as i64 - (dom_get_attr as i64 + 5)) else {
            return DomRefreshState::NotTriggered;
        };
        let Ok(rel_find) = i32::try_from(stub3_addr as i64 - (dom_find_cache as i64 + 5)) else {
            return DomRefreshState::NotTriggered;
        };
        let mut jmp_ovr = [0xE9u8; 5];
        jmp_ovr[1..5].copy_from_slice(&rel_ovr.to_le_bytes());
        let mut jmp_attr = [0xE9u8, 0, 0, 0, 0, 0x90, 0x90];
        jmp_attr[1..5].copy_from_slice(&rel_attr.to_le_bytes());
        let mut jmp_find = [0xE9u8; 5];
        jmp_find[1..5].copy_from_slice(&rel_find.to_le_bytes());

        let ovr_ok = cur_ovr == ORIG_OVR_5 || cur_ovr == jmp_ovr;
        let attr_ok = cur_attr == ORIG_ATTR_7 || cur_attr == jmp_attr;
        let find_ok = cur_find == ORIG_FIND_5 || cur_find == jmp_find;
        if !ovr_ok || !attr_ok {
            return DomRefreshState::NotTriggered;
        }

        // 检查代码洞为空白零填充或已写入我们的桩
        let mut cave_head = [0u8; 16];
        let mut stub3_head = [0u8; 16];
        if p.read_bytes(cave_addr, &mut cave_head).is_err()
            || p.read_bytes(stub3_addr, &mut stub3_head).is_err()
        {
            return DomRefreshState::NotTriggered;
        }
        let already_written = cave_head[0] == 0x83 && cave_head[1] == 0x3D;
        let is_zero = cave_head.iter().all(|&b| b == 0);
        if !already_written && !is_zero {
            return DomRefreshState::NotTriggered;
        }

        if p.make_rwx(cave_addr, 0x180).is_err() {
            return DomRefreshState::NotTriggered;
        }

        if !already_written {
            let Some(stub1) =
                Self::build_dom_refresh_stub(stub1_addr, flag_addr, done_addr, dom_update, &ORIG_OVR_5, dom_get_ovr + 5)
            else {
                return DomRefreshState::NotTriggered;
            };
            let Some(stub2) = Self::build_dom_refresh_stub(
                stub2_addr,
                flag_addr,
                done_addr,
                dom_update,
                &ORIG_ATTR_7,
                dom_get_attr + 7,
            ) else {
                return DomRefreshState::NotTriggered;
            };
            if stub1.len() > 0x78 || stub2.len() > 0x6C {
                return DomRefreshState::NotTriggered;
            }
            if p.write_bytes(stub1_addr, &stub1).is_err()
                || p.write_bytes(stub2_addr, &stub2).is_err()
                || p.write::<u32>(flag_addr, 0).is_err()
                || p.write::<u32>(done_addr, 0).is_err()
            {
                return DomRefreshState::NotTriggered;
            }
        }

        // 同时安装 stub3 (DOM::FindPlayerCache 0x7C20A50，覆盖球队中心/球队管理/赛前共 12 处调用点)
        let stub3_written = stub3_head[0] == 0x83 && stub3_head[1] == 0x3D;
        let stub3_zero = stub3_head.iter().all(|&b| b == 0);
        if find_ok && (stub3_written || stub3_zero) {
            if stub3_zero {
                if let Some(stub3) = Self::build_dom_refresh_stub(
                    stub3_addr,
                    flag_addr,
                    done_addr,
                    dom_update,
                    &ORIG_FIND_5,
                    dom_find_cache + 5,
                ) {
                    if stub3.len() <= 0x6C && p.write_bytes(stub3_addr, &stub3).is_ok() && cur_find == ORIG_FIND_5 {
                        let _ = p.patch_code(dom_find_cache, &jmp_find);
                    }
                }
            } else if cur_find == ORIG_FIND_5 {
                let _ = p.patch_code(dom_find_cache, &jmp_find);
            }
        }

        if cur_ovr == ORIG_OVR_5 && p.patch_code(dom_get_ovr, &jmp_ovr).is_err() {
            return DomRefreshState::NotTriggered;
        }
        if cur_attr == ORIG_ATTR_7 && p.patch_code(dom_get_attr, &jmp_attr).is_err() {
            return DomRefreshState::NotTriggered;
        }

        let prev_done = p.read::<u32>(done_addr).unwrap_or(0);
        if p.write::<u32>(flag_addr, 1).is_err() {
            return DomRefreshState::NotTriggered;
        }
        for _ in 0..12 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            if p.read::<u32>(done_addr).unwrap_or(prev_done) != prev_done {
                return DomRefreshState::RefreshedNow;
            }
        }
        DomRefreshState::ArmedPendingUi
    }

    /// 写入单个或全部球员的实时生涯状态(Form)、比赛经验值(MatchActiveXp)、士气(Morale)、体能/伤病(Fitness)和黄牌/停赛(Suspension)
    /// 并触发 DynamicOverallManager 重算动态总评箭头与各项能力加成
    /// 返回 (form_updated, morale_updated, xp_updated, fitness_updated, susp_cleared, dom_refresh_state)
    fn apply_form_morale_heal(
        &self,
        p: &GameProcess,
        target_pid: Option<u32>,
        team_id: Option<i32>,
        squad_pids: &HashSet<u32>,
        form_0_to_5: Option<i32>,
        heal_and_clear: bool,
    ) -> (usize, usize, usize, usize, usize, DomRefreshState) {
        let mut form_cnt = 0usize;
        let mut morale_cnt = 0usize;
        let mut xp_cnt = 0usize;
        let mut fit_cnt = 0usize;
        let mut susp_cnt = 0usize;

        if let Some(level) = form_0_to_5 {
            // 实测 FC27 DynamicOverallManager & PlayerGrowthManager 查找表:
            //   Form tier 为 1..5 (1=-3, 2=-2, 3=0, 4=+1..+15, 5=+2..+18 火热!)
            //   Morale 5种性格的 Tier 4 (Very Happy, +1..+7 最高加成) 区间分别为 [85,105)/[85,105)/[80,100)/[85,100)/[80,95)
            //   写入 92 精准命中全部 5 种性格的 Tier 4 (Very Happy 最高能力加成)!
            //   MatchActiveXp (比赛经验值, pgm+0x3D0 阈值: <=75极差, <=110差, <=170一般, <=220良好, >220极佳!)
            //   5场滑动均值写入 300 (>220) 即可精准拉满最高档「极佳」!
            let (form_score, form_tier, rating, morale_score, match_xp): (i32, u8, f32, i32, i32) =
                match level.clamp(0, 5) {
                    0 => (20, 1, 4.5, 10, 30),
                    1 => (40, 2, 5.2, 30, 90),
                    2 => (52, 3, 6.0, 52, 140),
                    3 => (60, 3, 6.5, 65, 140),
                    4 => (75, 4, 8.2, 75, 195),
                    _ => (100, 5, 10.0, 92, 300),
                };

            // 1. PlayerFormManager: *(PFM + 0x1C0) -> node { teamid, beg @ +0x08, end @ +0x10 }, stride 0x78
            if let Some(pfm) = self.form_mgr {
                if let Ok(node) = p.read::<u64>(pfm + 0x1C0) {
                    if is_valid_ptr(node) {
                        let beg = p.read::<u64>(node as usize + 0x08).unwrap_or(0);
                        let end = p.read::<u64>(node as usize + 0x10).unwrap_or(0);
                        if is_valid_ptr(beg) && end > beg && (end - beg) <= 200 * 0x78 {
                            let n = ((end - beg) as usize) / 0x78;
                            for i in 0..n {
                                let addr = beg as usize + i * 0x78;
                                let pid = p.read::<i32>(addr).unwrap_or(-1);
                                if pid <= 0 {
                                    continue;
                                }
                                if target_pid.is_some_and(|want| want != pid as u32) {
                                    continue;
                                }
                                if p.write::<i32>(addr + 0x04, form_score).is_ok() {
                                    let _ = p.write::<u8>(addr + 0x08, form_tier);
                                    for r in 0..10usize {
                                        let _ = p.write::<f32>(addr + 0x0C + r * 4, rating);
                                    }
                                    // PFM::TryPromoteTier5 (0x7EB128D) 要求 +0x58 (u16) > [PFM+0x1B4] (=80)
                                    if form_tier >= 5 {
                                        let cur_s = p.read::<u16>(addr + 0x58).unwrap_or(0);
                                        if cur_s < 100 {
                                            let _ = p.write::<u16>(addr + 0x58, 100);
                                        }
                                    }
                                    form_cnt += 1;
                                }
                            }
                        }
                    }
                }
            }

            // 2. PlayerMoraleManager: PMM + 0x528 = beg, +0x530 = end, stride 0x60
            if let Some(pmm) = self.morale_mgr {
                let beg = p.read::<u64>(pmm + 0x528).unwrap_or(0);
                let end = p.read::<u64>(pmm + 0x530).unwrap_or(0);
                if is_valid_ptr(beg) && end > beg && (end - beg) <= 200 * 0x60 {
                    let n = ((end - beg) as usize) / 0x60;
                    for i in 0..n {
                        let addr = beg as usize + i * 0x60;
                        let pid = p.read::<i32>(addr).unwrap_or(-1);
                        if pid <= 0 {
                            continue;
                        }
                        if target_pid.is_some_and(|want| want != pid as u32) {
                            continue;
                        }
                        let mut ok = true;
                        for off in [0x18usize, 0x1C, 0x20, 0x24, 0x28, 0x2C, 0x34] {
                            ok &= p.write::<i32>(addr + off, morale_score).is_ok();
                        }
                        let _ = p.write::<f32>(addr + 0x30, morale_score as f32);
                        let _ = p.write::<f32>(addr + 0x38, morale_score as f32);
                        if ok {
                            morale_cnt += 1;
                        }
                    }
                }
            }

            // 2b. PlayerGrowthManager (hub[0x51]): PGM + 0x658 = beg, +0x660 = end, stride 0xAC
            //     entry+0x00 = player_id, entry+0x94..+0xA7 = mMatchActiveXp[5] (5 场滑动比赛经验值)
            if let Some(pgm) = self.growth_mgr {
                let beg = p.read::<u64>(pgm + 0x658).unwrap_or(0);
                let end = p.read::<u64>(pgm + 0x660).unwrap_or(0);
                if is_valid_ptr(beg) && end > beg && (end - beg) % 0xAC == 0 && (end - beg) <= 300 * 0xAC {
                    let n = ((end - beg) as usize) / 0xAC;
                    for i in 0..n {
                        let addr = beg as usize + i * 0xAC;
                        let pid = p.read::<i32>(addr).unwrap_or(-1);
                        if pid <= 0 {
                            continue;
                        }
                        if target_pid.is_some_and(|want| want != pid as u32) {
                            continue;
                        }
                        let mut ok = true;
                        for k in 0..5usize {
                            ok &= p.write::<i32>(addr + 0x94 + k * 4, match_xp).is_ok();
                        }
                        if ok {
                            xp_cnt += 1;
                        }
                    }
                }
            }
        }

        if heal_and_clear {
            // 3. FitnessManager: FM + 0x6C30 = beg, +0x6C38 = end, stride 0x14 (pid, -1, inj_date, inj_id, sev, energy)
            if let Some(fm) = self.fitness_mgr {
                let beg = p.read::<u64>(fm + 0x6C30).unwrap_or(0);
                let end = p.read::<u64>(fm + 0x6C38).unwrap_or(0);
                if is_valid_ptr(beg) && end > beg && (end - beg) <= 6000 * 0x14 {
                    let n = ((end - beg) as usize) / 0x14;
                    for i in 0..n {
                        let addr = beg as usize + i * 0x14;
                        let pid = p.read::<i32>(addr).unwrap_or(-1);
                        if pid <= 0 {
                            continue;
                        }
                        let pid_u = pid as u32;
                        let matched = match target_pid {
                            Some(want) => want == pid_u,
                            None => squad_pids.contains(&pid_u),
                        };
                        if !matched {
                            continue;
                        }
                        let _ = p.write::<i32>(addr + 0x08, 20080101);
                        let _ = p.write::<u8>(addr + 0x0C, 0);
                        let _ = p.write::<u8>(addr + 0x0D, 0);
                        if p.write::<u8>(addr + 0x0E, 100).is_ok() {
                            fit_cnt += 1;
                        }
                    }
                }
            }

            // 4. SuspensionManager: SM + 0x18 = beg, +0x20 = end, stride 0x10 (pid, teamid, count, comp_id)
            if let Some(sm) = self.suspension_mgr {
                let beg = p.read::<u64>(sm + 0x18).unwrap_or(0);
                let end = p.read::<u64>(sm + 0x20).unwrap_or(0);
                if is_valid_ptr(beg) && end > beg && (end - beg) <= 6000 * 0x10 {
                    let n = ((end - beg) as usize) / 0x10;
                    for i in 0..n {
                        let addr = beg as usize + i * 0x10;
                        let pid = p.read::<i32>(addr).unwrap_or(-1);
                        let tid = p.read::<i32>(addr + 4).unwrap_or(-1);
                        let cnt_val = p.read::<i32>(addr + 8).unwrap_or(0);
                        if cnt_val == 0 {
                            continue;
                        }
                        let matched = match target_pid {
                            Some(want) => pid > 0 && want == pid as u32,
                            None => {
                                team_id.is_some_and(|ct| ct == tid)
                                    || (pid > 0 && squad_pids.contains(&(pid as u32)))
                            }
                        };
                        if matched && p.write::<i32>(addr + 8, 0).is_ok() {
                            susp_cnt += 1;
                        }
                    }
                }
            }
        }

        let dom_state = if form_cnt > 0 || morale_cnt > 0 {
            if let Some(level) = form_0_to_5 {
                let (df, dm): (i8, i8) = match level.clamp(0, 5) {
                    0 => (-3, -2),
                    1 => (-2, -1),
                    2 | 3 => (0, 0),
                    4 => (1, 1),
                    _ => (2, 1),
                };
                let _ = self.patch_live_dom_cache(p, target_pid, df, dm);
            }
            Self::trigger_dom_refresh(p)
        } else {
            DomRefreshState::NotTriggered
        };

        (form_cnt, morale_cnt, xp_cnt, fit_cnt, susp_cnt, dom_state)
    }
}

fn resolve_service_mgr_ptr(p: &GameProcess) -> Option<usize> {
    let vt = p.read::<u64>(p.module_base + 0xBF34508).ok()?;
    if !is_valid_ptr(vt) {
        return None;
    }
    let fn_addr = p.read::<u64>(vt as usize + 0x38).ok()?;
    if !is_valid_ptr(fn_addr) {
        return None;
    }
    let mut ins = [0u8; 7];
    p.read_bytes(fn_addr as usize, &mut ins).ok()?;
    if ins[0] == 0x48 && ins[1] == 0x8B && ins[2] == 0x0D {
        let target = p.read_rip_target(fn_addr as usize, 3, 7).ok()?;
        if target > p.module_base && target < p.module_base + p.module_size {
            return Some(target);
        }
    }
    None
}

impl TdbClient {
    pub fn open(p: &GameProcess, cfg: &Config) -> Result<Self> {
        let ptr_addr = resolve_fifa_db_ptr(p, cfg);
        let mut fifa_db: u64 = p.read(ptr_addr).unwrap_or(0);
        if !is_valid_ptr(fifa_db) {
            if let Some(via_sl) = query_fifa_db_via_service_locator(p) {
                fifa_db = via_sl;
            }
        }
        if !is_valid_ptr(fifa_db) {
            bail!("游戏内存数据库尚未初始化 (请确认游戏已进入主菜单或存档)");
        }
        let tdb_db: u64 = p.read(fifa_db as usize + 0x08)?;
        if !is_valid_ptr(tdb_db) {
            bail!("TDB 实例为空 (g_FifaDatabase+0x08)");
        }
        let tdb_storage: u64 = p.read(tdb_db as usize + 0x10)?;
        let tables_arr: u64 = p.read(tdb_db as usize + 0x30)?;
        let num_tables: u32 = p.read(tdb_db as usize + 0x38)?;
        if !is_valid_ptr(tables_arr) || num_tables == 0 || num_tables > 4096 {
            bail!("TDB 表目录无效 (num_tables={num_tables})");
        }
        Ok(Self {
            fifa_db_addr: fifa_db as usize,
            tdb_db_addr: tdb_db as usize,
            tdb_storage_addr: tdb_storage as usize,
            num_tables: num_tables as usize,
            tables_arr_addr: tables_arr as usize,
        })
    }

    fn find_raw_table_in_storage(&self, p: &GameProcess, table_id: i32) -> Option<usize> {
        if !is_valid_ptr(self.tdb_storage_addr as u64) {
            return None;
        }
        let mut node = p.read::<u64>(self.tdb_storage_addr + 0x10).ok()?;
        for _ in 0..4096 {
            if !is_valid_ptr(node) {
                break;
            }
            let tid: i32 = p.read(node as usize + 0x40).ok()?;
            if tid == table_id {
                return Some(node as usize);
            }
            node = p.read::<u64>(node as usize + 0x08).ok()?;
        }
        None
    }

    pub fn open_table(&self, p: &GameProcess, name: &str) -> Result<TdbTable> {
        let want_hash = tdb_hash(name);
        let mut entries = vec![0u8; self.num_tables * 0x68];
        p.read_bytes(self.tables_arr_addr, &mut entries)?;

        let mut matched: Option<(i32, u64, u64, u8)> = None;
        for i in 0..self.num_tables {
            let e = &entries[i * 0x68..(i + 1) * 0x68];
            let h = u32::from_le_bytes(e[0x10..0x14].try_into().unwrap());
            if h == want_hash {
                let tid = i32::from_le_bytes(e[0x14..0x18].try_into().unwrap());
                let raw_ptr = u64::from_le_bytes(e[0x28..0x30].try_into().unwrap());
                let fdesc_ptr = u64::from_le_bytes(e[0x30..0x38].try_into().unwrap());
                let nfields = e[0x38];
                matched = Some((tid, raw_ptr, fdesc_ptr, nfields));
                break;
            }
        }
        let (table_id, cached_raw, fdesc_ptr, num_fields) =
            matched.ok_or_else(|| anyhow!("在内存中找不到 TDB 表 \"{name}\" (hash={want_hash:#X})"))?;

        let raw_addr = if is_valid_ptr(cached_raw) {
            cached_raw as usize
        } else {
            self.find_raw_table_in_storage(p, table_id)
                .ok_or_else(|| anyhow!("表 \"{name}\" (id={table_id}) 尚未加载到 TDBStorage"))?
        };

        let mut hdr = [0u8; 0x84];
        p.read_bytes(raw_addr, &mut hdr)?;
        let record_buf = u64::from_le_bytes(hdr[0x30..0x38].try_into().unwrap());
        let huffman_pool = u64::from_le_bytes(hdr[0x38..0x40].try_into().unwrap());
        let record_size = u32::from_le_bytes(hdr[0x44..0x48].try_into().unwrap()) as usize;
        let huffman_size = u32::from_le_bytes(hdr[0x50..0x54].try_into().unwrap()) as usize;
        let total_records = u16::from_le_bytes(hdr[0x7C..0x7E].try_into().unwrap()) as usize;
        let num_raw_fields = hdr[0x82] as usize;
        if !is_valid_ptr(record_buf) && total_records > 0 {
            bail!("表 \"{name}\" 记录缓冲区指针无效");
        }

        let mut raw_cols = vec![0u8; num_raw_fields * 0x10];
        if num_raw_fields > 0 {
            p.read_bytes(raw_addr + 0x84, &mut raw_cols)?;
        }

        let mut fields = HashMap::new();
        if is_valid_ptr(fdesc_ptr) && num_fields > 0 {
            let mut fbuf = vec![0u8; num_fields as usize * 0x50];
            p.read_bytes(fdesc_ptr as usize, &mut fbuf)?;
            for i in 0..num_fields as usize {
                let d = &fbuf[i * 0x50..(i + 1) * 0x50];
                let fhash = u32::from_le_bytes(d[0x10..0x14].try_into().unwrap());
                let fidx = d[0x1E];
                let min_val = i32::from_le_bytes(d[0x20..0x24].try_into().unwrap());
                let max_val = i32::from_le_bytes(d[0x24..0x28].try_into().unwrap());
                if (fidx as usize) < num_raw_fields {
                    let c = &raw_cols[fidx as usize * 0x10..(fidx as usize + 1) * 0x10];
                    let col_type = u32::from_le_bytes(c[0x00..0x04].try_into().unwrap());
                    let bit_offset = u32::from_le_bytes(c[0x04..0x08].try_into().unwrap());
                    let bit_depth = u32::from_le_bytes(c[0x0C..0x10].try_into().unwrap());
                    fields.insert(
                        fhash,
                        TdbField {
                            hash: fhash,
                            field_idx: fidx,
                            col_type,
                            bit_offset,
                            bit_depth,
                            min_val,
                            max_val,
                        },
                    );
                }
            }
        }

        Ok(TdbTable {
            name: name.to_string(),
            table_id,
            raw_table_addr: raw_addr,
            record_buf_addr: record_buf as usize,
            huffman_pool_addr: huffman_pool as usize,
            huffman_pool_size: huffman_size,
            record_size,
            total_records,
            fields,
        })
    }
}

pub const FREE_AGENTS_TEAM_ID: i32 = 111592;
const NON_CLUB_LEAGUES: &[i32] = &[78, 2136, 2255];
const SPECIAL_TEAM_IDS: &[i32] = &[131368, 131680];

#[derive(Debug, Clone)]
pub struct TdbTeam {
    pub team_id: i32,
    pub name: String,
    pub is_free_agent: bool,
    pub is_national: bool,
    pub is_special: bool,
    pub search_key: String,
}

pub const ROLE_FIELDS: [&str; 9] = [
    "role1", "role2", "role3", "role4", "role5", "role6", "role7", "role8", "role9",
];

/// 将 role1..9 中全部 Role+ (1..=99) 升级为对应的 Role++ (+100)，若目标 Role++ 已存在则去重清零
pub fn upgrade_roles_to_plusplus(roles: &[i32; 9]) -> ([i32; 9], usize) {
    let mut out = *roles;
    let mut upgraded = 0usize;
    let mut existing_pp: HashSet<i32> = roles.iter().copied().filter(|&r| r >= 100).collect();
    for slot in &mut out {
        let v = *slot;
        if (1..=99).contains(&v) {
            let target = v + 100;
            if existing_pp.insert(target) {
                *slot = target;
            } else {
                *slot = 0;
            }
            upgraded += 1;
        }
    }
    (out, upgraded)
}

#[derive(Debug, Clone)]
pub struct TdbPlayer {
    pub row_index: usize,
    pub link_row: Option<usize>, // teamplayerlinks 对应行，用于直改状态 Form / 伤病 / 红黄牌
    pub player_id: u32,
    pub name: String,
    pub search_key: String,
    pub team_id: i32,
    pub team_name: String,
    pub overall: i32,
    pub potential: i32,
    pub height: i32,          // 身高 (cm)
    pub origin: PlayerOrigin, // 来源分类：传奇 / 英雄 / 名人堂 / EA 现役
    pub skill_moves: i32,     // 0..4 (显示为 +1★)
    pub weak_foot: i32,   // 1..5
    pub form: i32,        // 0..5 (teamplayerlinks.form)
    pub injury: i32,      // 0 = 健康
    pub birthdate: i32,
    pub positions: Vec<i32>,
    pub roles: [i32; 9], // players.role1..role9 (1..99 = Role+, 101..199 = Role++)
    pub trait1: u32,
    pub trait2: u32,
    pub icontrait1: u32,
    pub icontrait2: u32,
}

impl TdbPlayer {
    pub fn playstyle_bits(&self) -> Vec<u32> {
        decode_masks(self.trait1, self.trait2)
    }

    pub fn playstyle_plus_bits(&self) -> Vec<u32> {
        decode_masks(self.icontrait1, self.icontrait2)
    }

    pub fn role_plus_count(&self) -> usize {
        self.roles.iter().filter(|&&r| (1..=99).contains(&r)).count()
    }

    pub fn role_plusplus_count(&self) -> usize {
        self.roles.iter().filter(|&&r| r >= 100).count()
    }
}

fn decode_masks(m1: u32, m2: u32) -> Vec<u32> {
    let mut out = Vec::new();
    for b in 0..30u32 {
        if (m1 & (1u32 << b)) != 0 {
            out.push(b);
        }
    }
    for b in 0..20u32 {
        if (m2 & (1u32 << b)) != 0 {
            out.push(30 + b);
        }
    }
    out
}

/// 单个球员在 TDB 中的完整可编辑字段快照 (同时用于保存原厂备份与修改后配置)
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlayerFieldSnapshot {
    pub overall: i32,
    pub potential: i32,
    pub skill_moves: i32,
    pub weak_foot: i32,
    pub birthdate: i32,
    #[serde(default)]
    pub positions: Vec<i32>,
    #[serde(default)]
    pub roles: Vec<i32>,
    #[serde(default)]
    pub trait1: u32,
    #[serde(default)]
    pub trait2: u32,
    #[serde(default)]
    pub icontrait1: u32,
    #[serde(default)]
    pub icontrait2: u32,
    #[serde(default)]
    pub form: Option<i32>,
    #[serde(default)]
    pub injury: Option<i32>,
    #[serde(default)]
    pub reds: Option<i32>,
    #[serde(default)]
    pub yellows: Option<i32>,
    /// 与 ALL_34_PLAYER_ATTRS 顺序一一对应 (34 项能力值)
    #[serde(default)]
    pub attrs: Vec<i32>,
}

/// 单个球员的持久化修改记录 (保留首次修改前的 original 原厂快照 + 最新 modified 快照)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedPlayerEdit {
    pub player_id: u32,
    pub name: String,
    pub team_name: String,
    pub original: PlayerFieldSnapshot,
    pub modified: PlayerFieldSnapshot,
}

fn default_true() -> bool {
    true
}

/// 持久化配置文件 (保存于 fc27_trainer.exe 同目录 fc27_player_edits.toml)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedEditsFile {
    #[serde(default = "default_true")]
    pub auto_reapply: bool,
    #[serde(default)]
    pub players: Vec<SavedPlayerEdit>,
}

impl Default for SavedEditsFile {
    fn default() -> Self {
        Self {
            auto_reapply: true,
            players: Vec::new(),
        }
    }
}

impl SavedEditsFile {
    pub fn file_path() -> PathBuf {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                return dir.join("fc27_player_edits.toml");
            }
        }
        PathBuf::from("fc27_player_edits.toml")
    }

    pub fn load_from_disk() -> Self {
        let p = Self::file_path();
        if let Ok(text) = std::fs::read_to_string(&p) {
            if let Ok(parsed) = toml::from_str::<Self>(&text) {
                return parsed;
            }
        }
        Self::default()
    }

    pub fn save_to_disk(&self) -> Result<PathBuf> {
        let p = Self::file_path();
        let text = toml::to_string_pretty(self)?;
        std::fs::write(&p, text)?;
        Ok(p)
    }

    pub fn find(&self, player_id: u32) -> Option<&SavedPlayerEdit> {
        self.players.iter().find(|e| e.player_id == player_id)
    }

    pub fn contains(&self, player_id: u32) -> bool {
        self.players.iter().any(|e| e.player_id == player_id)
    }

    /// 写入或更新某球员记录；若已存在则永远保留首次修改前的 original 原厂快照
    pub fn upsert(
        &mut self,
        player_id: u32,
        name: String,
        team_name: String,
        original_if_new: Option<PlayerFieldSnapshot>,
        modified: PlayerFieldSnapshot,
    ) {
        if let Some(existing) = self.players.iter_mut().find(|e| e.player_id == player_id) {
            existing.name = name;
            existing.team_name = team_name;
            existing.modified = modified;
        } else if let Some(original) = original_if_new {
            self.players.push(SavedPlayerEdit {
                player_id,
                name,
                team_name,
                original,
                modified,
            });
        }
    }

    pub fn remove(&mut self, player_id: u32) -> Option<SavedPlayerEdit> {
        let pos = self.players.iter().position(|e| e.player_id == player_id)?;
        Some(self.players.remove(pos))
    }
}

/// 单人内存直改补丁
#[derive(Debug, Clone, Default)]
pub struct DirectPlayerWrite {
    pub overall: Option<i32>,
    pub potential: Option<i32>,
    pub all_attrs_99: bool,
    pub skill_moves: Option<i32>,
    pub weak_foot: Option<i32>,
    pub form: Option<i32>, // 0..5 (teamplayerlinks.form)
    pub heal_and_clear_cards: bool,
    pub add_birthdate_days: Option<i32>,
    pub positions: Option<(Vec<i32>, bool)>, // (pos_ids, append_mode)
    pub upgrade_roles_plusplus: bool,        // 将 role1..9 中全部 Role+ (1..99) 升级为 Role++ (+100)
    pub playstyles: Option<Vec<u32>>,
    pub playstyles_plus: Option<Vec<u32>>,
    pub replace_playstyles: bool,
}

/// 生涯模式我方全队内存直改配置 (零 Live Editor 依赖)
#[derive(Debug, Clone, Default)]
pub struct CareerBatchWrite {
    pub team_max_form_and_heal: bool, // 全队状态 Form=5 + 治愈伤病 + 清红黄牌
    pub team_anti_aging: bool,        // 老将防衰退 (年轻5岁 + 潜力不低于总评)
    pub team_5star_all: bool,         // 全队 5★花式 + 5★逆足
    pub team_roles_plusplus: bool,    // 全队 FC IQ 角色熟练度 + 一键全升 ++ (role1..9)
    pub team_potential_99: bool,      // 全队潜力 99
    pub team_all_99: bool,            // 全队总评 + 全部 34 项能力 99
    pub team_apply_playstyles: bool,  // 全队批量加上已选 PlayStyles / PlayStyle+
    pub youth_potential_99: bool,     // 青训学院全员潜力 99 (career_youthplayers)
    pub boost_club_rating: bool,      // 俱乐部估值/盈利/青训评级拉满 (teams)
}

/// 单个球员修改前的 TDB 原始字节快照，用于一键恢复默认数据/风格
#[derive(Clone)]
struct TdbPlayerBackup {
    player_row: usize,
    player_bytes: Vec<u8>,
    link_backup: Option<(usize, Vec<u8>)>,
    snapshot: TdbPlayer,
}

/// 批量转会前的 TDB 原始字节快照，用于一键无损撤销上次批量转会
#[derive(Clone)]
struct TransferBatchUndo {
    link_rows: Vec<(usize, Vec<u8>)>,
    player_rows: Vec<(usize, Vec<u8>)>,
    cm_sheet_rows: Vec<(usize, Vec<u8>)>,
    sheet_rows: Vec<(usize, Vec<u8>)>,
    def_sheet_rows: Vec<(usize, Vec<u8>)>,
    loan_rows: Vec<(usize, Vec<u8>)>,
    player_meta: Vec<(usize, i32, String)>, // (catalog_idx, old_team_id, old_team_name)
    target_team_name: String,
    transferred_count: usize,
    touched_career_team: bool,
}

pub struct PlayerCatalog {
    pub fifa_db_addr: usize,
    pub tdb_db_addr: usize,
    pub players_table: TdbTable,
    pub links_table: Option<TdbTable>,
    pub teams_table: Option<TdbTable>,
    pub youth_table: Option<TdbTable>,
    pub cm_teamsheets_table: Option<TdbTable>,
    pub teamsheets_table: Option<TdbTable>,
    pub default_teamsheets_table: Option<TdbTable>,
    pub loans_table: Option<TdbTable>,
    pub players: Vec<TdbPlayer>,
    pub teams: Vec<TdbTeam>,
    pub total_tables: usize,
    pub career_team: Option<(i32, String)>,
    pub youth_player_ids: Vec<u32>,
    team_rows: HashMap<i32, usize>,
    player_backups: HashMap<u32, TdbPlayerBackup>,
    last_transfer_undo: Option<TransferBatchUndo>,
}

impl PlayerCatalog {
    pub fn load(p: &GameProcess, cfg: &Config) -> Result<Self> {
        let client = TdbClient::open(p, cfg)?;

        // 1. 加载 playernames (+ dcplayernames)
        let mut names: HashMap<i32, String> = HashMap::with_capacity(65536);
        for tbl_name in ["playernames", "dcplayernames"] {
            if let Ok(nt) = client.open_table(p, tbl_name) {
                if let (Ok(f_id), Ok(f_name)) = (nt.field("nameid"), nt.field("name")) {
                    let pool = nt.read_huffman_pool(p);
                    if let Ok(buf) = nt.read_all_rows(p) {
                        for row in 0..nt.total_records {
                            let id = TdbTable::get_int_local(&buf, nt.record_size, row, f_id);
                            let s = TdbTable::get_str_local(&buf, &pool, nt.record_size, row, f_name);
                            if !s.is_empty() {
                                names.insert(id, s);
                            }
                        }
                    }
                }
            }
        }

        // 1b. 加载 editedplayernames (传奇/自定义名称)
        let mut edited_names: HashMap<u32, String> = HashMap::new();
        if let Ok(et) = client.open_table(p, "editedplayernames") {
            if let Ok(f_pid) = et.field("playerid") {
                let f_cn = et.field("commonname").ok();
                let f_fn = et.field("firstname").ok();
                let f_sn = et.field("surname").ok();
                let pool = et.read_huffman_pool(p);
                if let Ok(buf) = et.read_all_rows(p) {
                    for row in 0..et.total_records {
                        let pid = TdbTable::get_int_local(&buf, et.record_size, row, f_pid);
                        if pid <= 0 {
                            continue;
                        }
                        let cn = f_cn
                            .map(|f| TdbTable::get_str_local(&buf, &pool, et.record_size, row, f))
                            .unwrap_or_default();
                        let display = if !cn.is_empty() {
                            cn
                        } else {
                            let fnm = f_fn
                                .map(|f| TdbTable::get_str_local(&buf, &pool, et.record_size, row, f))
                                .unwrap_or_default();
                            let snm = f_sn
                                .map(|f| TdbTable::get_str_local(&buf, &pool, et.record_size, row, f))
                                .unwrap_or_default();
                            match (fnm.is_empty(), snm.is_empty()) {
                                (false, false) => format!("{fnm} {snm}"),
                                (false, true) => fnm,
                                (true, false) => snm,
                                (true, true) => String::new(),
                            }
                        };
                        if !display.is_empty() {
                            edited_names.insert(pid as u32, display);
                        }
                    }
                }
            }
        }

        // 2. 加载 teams (teamid -> teamname & row_index)
        let mut team_names: HashMap<i32, String> = HashMap::with_capacity(2048);
        let mut team_rows: HashMap<i32, usize> = HashMap::with_capacity(2048);
        let teams_table = client.open_table(p, "teams").ok();
        if let Some(ref tt) = teams_table {
            if let (Ok(f_id), Ok(f_name)) = (tt.field("teamid"), tt.field("teamname")) {
                let pool = tt.read_huffman_pool(p);
                if let Ok(buf) = tt.read_all_rows(p) {
                    for row in 0..tt.total_records {
                        let id = TdbTable::get_int_local(&buf, tt.record_size, row, f_id);
                        let s = TdbTable::get_str_local(&buf, &pool, tt.record_size, row, f_name);
                        if id > 0 {
                            team_rows.insert(id, row);
                            if !s.is_empty() {
                                team_names.insert(id, s);
                            }
                        }
                    }
                }
            }
        }

        // 2a. 加载 leagues & leagueteamlinks 以区分正式俱乐部 vs 国家队/特殊全明星队
        let mut national_leagues: HashSet<i32> = HashSet::from([78, 2136]);
        if let Ok(lt) = client.open_table(p, "leagues") {
            if let Ok(f_lid) = lt.field("leagueid") {
                let f_lvl = lt.field("level").ok();
                if let Ok(buf) = lt.read_all_rows(p) {
                    for row in 0..lt.total_records {
                        let lid = TdbTable::get_int_local(&buf, lt.record_size, row, f_lid);
                        let lvl = f_lvl
                            .map(|f| TdbTable::get_int_local(&buf, lt.record_size, row, f))
                            .unwrap_or(0);
                        if lid > 0 && lvl == 5 {
                            national_leagues.insert(lid);
                        }
                    }
                }
            }
        }
        let mut team_league: HashMap<i32, i32> = HashMap::with_capacity(2048);
        if let Ok(ltl) = client.open_table(p, "leagueteamlinks") {
            if let (Ok(f_tid), Ok(f_lid)) = (ltl.field("teamid"), ltl.field("leagueid")) {
                if let Ok(buf) = ltl.read_all_rows(p) {
                    for row in 0..ltl.total_records {
                        let tid = TdbTable::get_int_local(&buf, ltl.record_size, row, f_tid);
                        let lid = TdbTable::get_int_local(&buf, ltl.record_size, row, f_lid);
                        if tid > 0 && lid > 0 {
                            team_league.insert(tid, lid);
                        }
                    }
                }
            }
        }

        // 2b. 自动从 cm_teamsheets 识别当前生涯模式我方球队 ID，并同时打开三张排兵布阵表
        let cm_teamsheets_table = client.open_table(p, "cm_teamsheets").ok();
        let teamsheets_table = client.open_table(p, "teamsheets").ok();
        let default_teamsheets_table = client.open_table(p, "default_teamsheets").ok();
        let loans_table = client.open_table(p, "playerloans").ok();
        let mut career_team: Option<(i32, String)> = None;
        if let Some(ref cm) = cm_teamsheets_table {
            if let Ok(f_tid) = cm.field("teamid") {
                if let Ok(buf) = cm.read_all_rows(p) {
                    for row in 0..cm.total_records {
                        let tid = TdbTable::get_int_local(&buf, cm.record_size, row, f_tid);
                        if tid > 0 {
                            let name = team_names
                                .get(&tid)
                                .cloned()
                                .unwrap_or_else(|| format!("Team #{tid}"));
                            career_team = Some((tid, name));
                            break;
                        }
                    }
                }
            }
        }

        if career_team.is_none() {
            if let Some(live_tid) = CareerLiveManagers::resolve(p).and_then(|cm| cm.live_career_team_id(p)) {
                let name = team_names
                    .get(&live_tid)
                    .cloned()
                    .unwrap_or_else(|| format!("Team #{live_tid}"));
                career_team = Some((live_tid, name));
            }
        }

        // 2c. 加载 career_youthplayers
        let youth_table = client.open_table(p, "career_youthplayers").ok();
        let mut youth_player_ids = Vec::new();
        if let Some(ref yt) = youth_table {
            if let Ok(f_pid) = yt.field("playerid") {
                if let Ok(buf) = yt.read_all_rows(p) {
                    for row in 0..yt.total_records {
                        let pid = TdbTable::get_int_local(&buf, yt.record_size, row, f_pid);
                        if pid > 0 {
                            youth_player_ids.push(pid as u32);
                        }
                    }
                }
            }
        }

        // 构造可选球队目录 (供批量转会选择目标球队)
        let classify_team = |tid: i32| -> (i32, bool, bool, bool) {
            let lid = team_league.get(&tid).copied().unwrap_or(0);
            let is_fa = tid == FREE_AGENTS_TEAM_ID;
            let is_nat = national_leagues.contains(&lid);
            let is_spec = (!is_fa && lid == 382)
                || NON_CLUB_LEAGUES.contains(&lid)
                || SPECIAL_TEAM_IDS.contains(&tid);
            (lid, is_fa, is_nat, is_spec)
        };

        let mut teams: Vec<TdbTeam> = Vec::with_capacity(team_names.len() + 1);
        let mut seen_fa = false;
        for (&tid, raw_name) in &team_names {
            let (_lid, is_fa, is_nat, is_spec) = classify_team(tid);
            if is_fa {
                seen_fa = true;
            }
            let display_name = if is_fa {
                "自由球员".to_string()
            } else {
                raw_name.clone()
            };
            let search_key = if is_fa {
                format!("自由球员 free agents {} {}", raw_name.to_lowercase(), tid)
            } else {
                format!("{} {}", display_name.to_lowercase(), tid)
            };
            teams.push(TdbTeam {
                team_id: tid,
                name: display_name,
                is_free_agent: is_fa,
                is_national: is_nat,
                is_special: is_spec,
                search_key,
            });
        }
        if !seen_fa {
            teams.push(TdbTeam {
                team_id: FREE_AGENTS_TEAM_ID,
                name: "自由球员".into(),
                is_free_agent: true,
                is_national: false,
                is_special: false,
                search_key: format!("自由球员 free agents {FREE_AGENTS_TEAM_ID}"),
            });
        }
        let career_tid_opt = career_team.as_ref().map(|(tid, _)| *tid);
        teams.sort_by(|a, b| {
            let rank = |t: &TdbTeam| -> u8 {
                if career_tid_opt == Some(t.team_id) {
                    0
                } else if t.is_free_agent {
                    1
                } else if !t.is_national && !t.is_special {
                    2
                } else {
                    3
                }
            };
            rank(a)
                .cmp(&rank(b))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.team_id.cmp(&b.team_id))
        });

        // 3. 加载 teamplayerlinks (playerid -> (teamid, link_row, form, injury, priority))
        // 关键：球星可能同时有俱乐部、国家队(league 78/2136)、全明星/特殊队(2255/382)多条链接，
        // 必须优先命中 生涯球队 > 常规俱乐部 > 自由球员(111592) > 其它，绝不误改国家队行！
        let links_table = client.open_table(p, "teamplayerlinks").ok();
        let mut player_link: HashMap<u32, (i32, usize, i32, i32, u8)> = HashMap::with_capacity(32768);
        if let Some(ref lt) = links_table {
            if let (Ok(f_pid), Ok(f_tid)) = (lt.field("playerid"), lt.field("teamid")) {
                let f_form = lt.field("form").ok();
                let f_inj = lt.field("injury").ok();
                if let Ok(buf) = lt.read_all_rows(p) {
                    for row in 0..lt.total_records {
                        let pid = TdbTable::get_int_local(&buf, lt.record_size, row, f_pid);
                        let tid = TdbTable::get_int_local(&buf, lt.record_size, row, f_tid);
                        if pid > 0 && tid > 0 {
                            let fm = f_form.map(|f| TdbTable::get_int_local(&buf, lt.record_size, row, f)).unwrap_or(3);
                            let inj = f_inj.map(|f| TdbTable::get_int_local(&buf, lt.record_size, row, f)).unwrap_or(0);
                            let (lid, is_fa, is_nat, is_spec) = classify_team(tid);
                            let prio: u8 = if career_tid_opt == Some(tid) {
                                4
                            } else if !is_fa && !is_nat && !is_spec && lid > 0 {
                                3
                            } else if is_fa {
                                2
                            } else if !is_nat && !is_spec {
                                1
                            } else {
                                0
                            };
                            let replace = match player_link.get(&(pid as u32)) {
                                Some(&(_, _, _, _, old_prio)) => prio > old_prio,
                                None => true,
                            };
                            if replace {
                                player_link.insert(pid as u32, (tid, row, fm, inj, prio));
                            }
                        }
                    }
                }
            }
        }

        // 4. 加载 players
        let db = &cfg.database;
        let pt = client.open_table(p, &db.players_table)?;
        let pbuf = pt.read_all_rows(p)?;
        let f_pid = pt.field("playerid")?;
        let f_fn = pt.field("firstnameid").ok();
        let f_ln = pt.field("lastnameid").ok();
        let f_cn = pt.field("commonnameid").ok();
        let f_ovr = pt.field("overallrating").ok();
        let f_pot = pt.field("potential").ok();
        let f_height = pt.field("height").ok();
        let f_sm = pt.field("skillmoves").ok();
        let f_wf = pt.field("weakfootabilitytypecode").ok();
        let f_bd = pt.field("birthdate").ok();
        let f_t1 = pt.field(&db.playstyle_field).ok();
        let f_t2 = pt.field(&db.playstyle_field2).ok();
        let f_it1 = pt.field(&db.playstyle_plus_field).ok();
        let f_it2 = pt.field(&db.playstyle_plus_field2).ok();
        let f_pos: Vec<Option<&TdbField>> = db.position_fields.iter().map(|pf| pt.field(pf).ok()).collect();
        let f_roles: [Option<&TdbField>; 9] = std::array::from_fn(|i| pt.field(ROLE_FIELDS[i]).ok());

        let mut players = Vec::with_capacity(pt.total_records);
        for row in 0..pt.total_records {
            let pid = TdbTable::get_int_local(&pbuf, pt.record_size, row, f_pid);
            if pid <= 0 {
                continue;
            }
            let pid_u = pid as u32;
            let full_name = if let Some(ed) = edited_names.get(&pid_u) {
                ed.clone()
            } else {
                let common = f_cn
                    .map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, row, f))
                    .and_then(|id| (id > 0).then(|| names.get(&id)).flatten())
                    .cloned();
                if let Some(c) = common {
                    c
                } else {
                    let first = f_fn
                        .map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, row, f))
                        .and_then(|id| names.get(&id))
                        .map(String::as_str)
                        .unwrap_or("");
                    let last = f_ln
                        .map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, row, f))
                        .and_then(|id| names.get(&id))
                        .map(String::as_str)
                        .unwrap_or("");
                    match (first.is_empty(), last.is_empty()) {
                        (false, false) => format!("{first} {last}"),
                        (false, true) => first.to_string(),
                        (true, false) => last.to_string(),
                        (true, true) => format!("Player #{pid_u}"),
                    }
                }
            };

            let (team_id, link_row, form, injury) = player_link
                .get(&pid_u)
                .map(|&(tid, lrow, fm, inj, _)| (tid, Some(lrow), fm, inj))
                .unwrap_or((0, None, 3, 0));
            let team_name = if team_id == FREE_AGENTS_TEAM_ID || team_id == 0 {
                "自由球员".into()
            } else {
                team_names
                    .get(&team_id)
                    .cloned()
                    .unwrap_or_else(|| format!("Team #{team_id}"))
            };

            let overall = f_ovr.map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, row, f)).unwrap_or(0);
            let potential = f_pot.map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, row, f)).unwrap_or(0);
            let height = f_height
                .map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, row, f))
                .unwrap_or(0);
            let origin = classify_player_origin(pid_u, edited_names.contains_key(&pid_u), overall);
            let skill_moves = f_sm.map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, row, f)).unwrap_or(0);
            let weak_foot = f_wf.map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, row, f)).unwrap_or(0);
            let birthdate = f_bd.map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, row, f)).unwrap_or(0);
            let trait1 = f_t1.map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, row, f) as u32).unwrap_or(0);
            let trait2 = f_t2.map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, row, f) as u32).unwrap_or(0);
            let icontrait1 = f_it1.map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, row, f) as u32).unwrap_or(0);
            let icontrait2 = f_it2.map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, row, f) as u32).unwrap_or(0);

            let mut positions = Vec::new();
            for pf in &f_pos {
                if let Some(f) = pf {
                    let v = TdbTable::get_int_local(&pbuf, pt.record_size, row, f);
                    if v >= 0 && v <= 28 && !positions.contains(&v) {
                        positions.push(v);
                    }
                }
            }
            let roles: [i32; 9] = std::array::from_fn(|i| {
                f_roles[i]
                    .map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, row, f))
                    .unwrap_or(0)
            });

            let search_key = if team_id == FREE_AGENTS_TEAM_ID || team_id == 0 {
                format!(
                    "{} {} 自由球员 free agents {}",
                    full_name.to_lowercase(),
                    origin.search_tag(),
                    pid_u
                )
            } else {
                format!(
                    "{} {} {} {}",
                    full_name.to_lowercase(),
                    origin.search_tag(),
                    team_name.to_lowercase(),
                    pid_u
                )
            };
            players.push(TdbPlayer {
                row_index: row,
                link_row,
                player_id: pid_u,
                name: full_name,
                search_key,
                team_id,
                team_name,
                overall,
                potential,
                height,
                origin,
                skill_moves,
                weak_foot,
                form,
                injury,
                birthdate,
                positions,
                roles,
                trait1,
                trait2,
                icontrait1,
                icontrait2,
            });
        }

        players.sort_by(|a, b| b.overall.cmp(&a.overall).then_with(|| a.player_id.cmp(&b.player_id)));

        Ok(Self {
            fifa_db_addr: client.fifa_db_addr,
            tdb_db_addr: client.tdb_db_addr,
            players_table: pt,
            links_table,
            teams_table,
            youth_table,
            cm_teamsheets_table,
            teamsheets_table,
            default_teamsheets_table,
            loans_table,
            players,
            teams,
            total_tables: client.num_tables,
            career_team,
            youth_player_ids,
            team_rows,
            player_backups: HashMap::new(),
            last_transfer_undo: None,
        })
    }

    /// 极速校验当前缓存的 TDB 句柄/表缓冲区/生涯存档球队是否已经变化（例如从主菜单进入生涯存档、切换存档或比赛结束返回后）
    pub fn is_stale(&self, p: &GameProcess, cfg: &Config) -> bool {
        let Ok(client) = TdbClient::open(p, cfg) else {
            return true;
        };
        if client.fifa_db_addr != self.fifa_db_addr || client.tdb_db_addr != self.tdb_db_addr {
            return true;
        }
        if let Ok(pt) = client.open_table(p, &cfg.database.players_table) {
            if pt.record_buf_addr != self.players_table.record_buf_addr
                || pt.total_records != self.players_table.total_records
            {
                return true;
            }
        } else {
            return true;
        }
        if let Ok(lt) = client.open_table(p, "teamplayerlinks") {
            match &self.links_table {
                Some(old) if old.record_buf_addr == lt.record_buf_addr && old.total_records == lt.total_records => {}
                _ => return true,
            }
        }
        if let Some(live_tid) = CareerLiveManagers::resolve(p).and_then(|cm| cm.live_career_team_id(p)) {
            if self.career_team.as_ref().map(|(t, _)| *t) != Some(live_tid) {
                return true;
            }
        }
        false
    }

    pub fn team_display_name(&self, team_id: i32) -> String {
        if team_id == FREE_AGENTS_TEAM_ID {
            return "自由球员".into();
        }
        self.teams
            .iter()
            .find(|t| t.team_id == team_id)
            .map(|t| t.name.clone())
            .unwrap_or_else(|| format!("Team #{team_id}"))
    }

    /// 搜索可供转会的俱乐部/自由球员 (默认过滤国家队与全明星特殊队)
    pub fn search_transfer_teams(&self, query: &str, limit: usize) -> Vec<&TdbTeam> {
        let terms: Vec<String> = query
            .split_whitespace()
            .map(|s| s.to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let mut out = Vec::with_capacity(limit);
        for t in &self.teams {
            if t.is_national || t.is_special {
                continue;
            }
            if terms.is_empty() || terms.iter().all(|q| t.search_key.contains(q)) {
                out.push(t);
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }

    pub fn last_transfer_summary(&self) -> Option<(usize, &str)> {
        self.last_transfer_undo
            .as_ref()
            .map(|u| (u.transferred_count, u.target_team_name.as_str()))
    }

    #[allow(dead_code)]
    pub fn search(&self, query: &str, limit: usize) -> Vec<usize> {
        let terms: Vec<String> = query
            .split_whitespace()
            .map(|s| s.to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let mut out = Vec::with_capacity(limit.min(self.players.len()));
        for (i, pl) in self.players.iter().enumerate() {
            if terms.is_empty() || terms.iter().all(|t| pl.search_key.contains(t)) {
                out.push(i);
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }

    /// 检查某球员是否已有修改前备份
    pub fn has_player_backup(&self, player_id: u32) -> bool {
        self.player_backups.contains_key(&player_id)
    }

    /// 读取单个球员当前的完整 TDB 字段快照 (用于首次修改前留存原厂备份 & 修改后持久化)
    pub fn capture_player_snapshot(
        &self,
        p: &GameProcess,
        cfg: &Config,
        player_id: u32,
    ) -> Result<(String, String, PlayerFieldSnapshot)> {
        let idx = self
            .players
            .iter()
            .position(|pl| pl.player_id == player_id)
            .ok_or_else(|| anyhow!("内存球员库中找不到 player_id={player_id}"))?;
        let pl = &self.players[idx];
        let pt = &self.players_table;
        let db = &cfg.database;

        let mut pbuf = vec![0u8; pt.record_size + 8];
        p.read_bytes(pt.record_buf_addr + pl.row_index * pt.record_size, &mut pbuf[..pt.record_size])?;

        let read_p = |fname: &str, default: i32| -> i32 {
            pt.field(fname)
                .map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, 0, f))
                .unwrap_or(default)
        };

        let mut positions = Vec::new();
        for fname in &db.position_fields {
            if let Ok(f) = pt.field(fname) {
                let v = TdbTable::get_int_local(&pbuf, pt.record_size, 0, f);
                if (0..=28).contains(&v) && !positions.contains(&v) {
                    positions.push(v);
                }
            }
        }
        let roles: Vec<i32> = ROLE_FIELDS.iter().map(|&fname| read_p(fname, 0)).collect();

        let mut attrs = Vec::with_capacity(ALL_34_PLAYER_ATTRS.len());
        for &attr in ALL_34_PLAYER_ATTRS {
            attrs.push(read_p(attr, 50));
        }

        let (mut form, mut injury, mut reds, mut yellows) = (None, None, None, None);
        if let (Some(lt), Some(lrow)) = (&self.links_table, pl.link_row) {
            let mut lbuf = vec![0u8; lt.record_size + 8];
            if p.read_bytes(lt.record_buf_addr + lrow * lt.record_size, &mut lbuf[..lt.record_size])
                .is_ok()
            {
                let read_l = |fname: &str| -> Option<i32> {
                    lt.field(fname)
                        .ok()
                        .map(|f| TdbTable::get_int_local(&lbuf, lt.record_size, 0, f))
                };
                form = read_l("form");
                injury = read_l("injury");
                reds = read_l("reds");
                yellows = read_l("yellows");
            }
        }

        let snap = PlayerFieldSnapshot {
            overall: read_p("overallrating", pl.overall),
            potential: read_p("potential", pl.potential),
            skill_moves: read_p("skillmoves", pl.skill_moves),
            weak_foot: read_p("weakfootabilitytypecode", pl.weak_foot),
            birthdate: read_p("birthdate", pl.birthdate),
            positions,
            roles,
            trait1: read_p(&db.playstyle_field, pl.trait1 as i32) as u32,
            trait2: read_p(&db.playstyle_field2, pl.trait2 as i32) as u32,
            icontrait1: read_p(&db.playstyle_plus_field, pl.icontrait1 as i32) as u32,
            icontrait2: read_p(&db.playstyle_plus_field2, pl.icontrait2 as i32) as u32,
            form,
            injury,
            reds,
            yellows,
            attrs,
        };
        Ok((pl.name.clone(), pl.team_name.clone(), snap))
    }

    /// 将完整字段快照写回游戏内存 TDB (用于重启后重应用修改 或 还原为原厂默认数据)
    pub fn apply_player_snapshot(
        &mut self,
        p: &GameProcess,
        cfg: &Config,
        player_id: u32,
        snap: &PlayerFieldSnapshot,
    ) -> Result<usize> {
        let idx = self
            .players
            .iter()
            .position(|pl| pl.player_id == player_id)
            .ok_or_else(|| anyhow!("内存球员库中找不到 player_id={player_id}"))?;
        let row = self.players[idx].row_index;
        let pt = &self.players_table;
        let db = &cfg.database;

        if snap.attrs.len() == ALL_34_PLAYER_ATTRS.len() {
            for (&attr, &val) in ALL_34_PLAYER_ATTRS.iter().zip(snap.attrs.iter()) {
                if pt.field(attr).is_ok() {
                    let _ = pt.write_int_live(p, row, attr, val.clamp(1, 99));
                }
            }
        }
        if pt.field("overallrating").is_ok() {
            let v = pt.write_int_live(p, row, "overallrating", snap.overall.clamp(1, 99))?;
            self.players[idx].overall = v;
        }
        if pt.field("potential").is_ok() {
            let v = pt.write_int_live(p, row, "potential", snap.potential.clamp(1, 99))?;
            self.players[idx].potential = v;
        }
        if pt.field("skillmoves").is_ok() {
            let v = pt.write_int_live(p, row, "skillmoves", snap.skill_moves.clamp(0, 4))?;
            self.players[idx].skill_moves = v;
        }
        if pt.field("weakfootabilitytypecode").is_ok() {
            let v = pt.write_int_live(p, row, "weakfootabilitytypecode", snap.weak_foot.clamp(1, 5))?;
            self.players[idx].weak_foot = v;
        }
        if snap.birthdate > 0 && pt.field("birthdate").is_ok() {
            let v = pt.write_int_live(p, row, "birthdate", snap.birthdate)?;
            self.players[idx].birthdate = v;
        }
        for (slot, fname) in db.position_fields.iter().enumerate() {
            if pt.field(fname).is_ok() {
                let val = snap.positions.get(slot).copied().unwrap_or(-1);
                let _ = pt.write_int_live(p, row, fname, val);
            }
        }
        self.players[idx].positions = snap.positions.clone();

        if snap.roles.len() == ROLE_FIELDS.len() {
            let mut restored_roles = [0i32; 9];
            for (slot, &fname) in ROLE_FIELDS.iter().enumerate() {
                let val = snap.roles[slot].clamp(0, 199);
                if pt.field(fname).is_ok() {
                    if let Ok(v) = pt.write_int_live(p, row, fname, val) {
                        restored_roles[slot] = v;
                    }
                }
            }
            self.players[idx].roles = restored_roles;
        }

        if pt.field(&db.playstyle_field).is_ok() {
            let _ = pt.write_int_live(p, row, &db.playstyle_field, snap.trait1 as i32);
            self.players[idx].trait1 = snap.trait1;
        }
        if pt.field(&db.playstyle_field2).is_ok() {
            let _ = pt.write_int_live(p, row, &db.playstyle_field2, snap.trait2 as i32);
            self.players[idx].trait2 = snap.trait2;
        }
        if pt.field(&db.playstyle_plus_field).is_ok() {
            let _ = pt.write_int_live(p, row, &db.playstyle_plus_field, snap.icontrait1 as i32);
            self.players[idx].icontrait1 = snap.icontrait1;
        }
        if pt.field(&db.playstyle_plus_field2).is_ok() {
            let _ = pt.write_int_live(p, row, &db.playstyle_plus_field2, snap.icontrait2 as i32);
            self.players[idx].icontrait2 = snap.icontrait2;
        }

        if let (Some(lt), Some(lrow)) = (&self.links_table, self.players[idx].link_row) {
            if let Some(fm) = snap.form {
                if lt.field("form").is_ok() {
                    let v = lt.write_int_live(p, lrow, "form", fm.clamp(0, 5))?;
                    self.players[idx].form = v;
                }
            }
            if let Some(inj) = snap.injury {
                if lt.field("injury").is_ok() {
                    let v = lt.write_int_live(p, lrow, "injury", inj.max(0))?;
                    self.players[idx].injury = v;
                }
            }
            if let Some(r) = snap.reds {
                if lt.field("reds").is_ok() {
                    let _ = lt.write_int_live(p, lrow, "reds", r.max(0));
                }
            }
            if let Some(y) = snap.yellows {
                if lt.field("yellows").is_ok() {
                    let _ = lt.write_int_live(p, lrow, "yellows", y.max(0));
                }
            }
        }
        Ok(idx)
    }

    pub fn forget_session_backup(&mut self, player_id: u32) {
        self.player_backups.remove(&player_id);
    }

    /// 将单个球员的 TDB 内存行按字节恢复到首次修改前的原始状态（含比赛风格/位置/能力/状态）
    pub fn restore_player(&mut self, p: &GameProcess, player_id: u32) -> Result<(usize, String)> {
        let bk = self
            .player_backups
            .remove(&player_id)
            .ok_or_else(|| anyhow!("该球员 (ID={player_id}) 本次会话尚未修改过，无需恢复"))?;
        p.write_bytes(
            self.players_table.record_buf_addr + bk.player_row * self.players_table.record_size,
            &bk.player_bytes,
        )?;
        if let (Some((lrow, lbytes)), Some(lt)) = (bk.link_backup, self.links_table.as_ref()) {
            let _ = p.write_bytes(lt.record_buf_addr + lrow * lt.record_size, &lbytes);
        }
        let name = bk.snapshot.name.clone();
        let idx = self
            .players
            .iter()
            .position(|pl| pl.player_id == player_id)
            .ok_or_else(|| anyhow!("找不到 player_id={player_id}"))?;
        self.players[idx] = bk.snapshot;
        Ok((idx, format!("已恢复球员 {name} (ID {player_id}) 的原始默认数据与比赛风格")))
    }

    /// 直接写回单个球员的实时内存数据
    pub fn apply_write(
        &mut self,
        p: &GameProcess,
        cfg: &Config,
        player_id: u32,
        patch: &DirectPlayerWrite,
    ) -> Result<String> {
        let idx = self
            .players
            .iter()
            .position(|pl| pl.player_id == player_id)
            .ok_or_else(|| anyhow!("内存球员库中找不到 player_id={player_id}"))?;
        let row = self.players[idx].row_index;

        // 首次修改前自动备份原始 TDB 行字节 (players + teamplayerlinks)，支持一键恢复默认
        if !self.player_backups.contains_key(&player_id) {
            let mut p_bytes = vec![0u8; self.players_table.record_size];
            if p.read_bytes(
                self.players_table.record_buf_addr + row * self.players_table.record_size,
                &mut p_bytes,
            )
            .is_ok()
            {
                let link_backup = self.players[idx].link_row.and_then(|lrow| {
                    let lt = self.links_table.as_ref()?;
                    let mut l_bytes = vec![0u8; lt.record_size];
                    p.read_bytes(lt.record_buf_addr + lrow * lt.record_size, &mut l_bytes).ok()?;
                    Some((lrow, l_bytes))
                });
                self.player_backups.insert(
                    player_id,
                    TdbPlayerBackup {
                        player_row: row,
                        player_bytes: p_bytes,
                        link_backup,
                        snapshot: self.players[idx].clone(),
                    },
                );
            }
        }

        let pt = &self.players_table;
        let db = &cfg.database;
        let mut changes = Vec::new();

        if let Some(ovr) = patch.overall {
            let v = pt.write_int_live(p, row, "overallrating", ovr.clamp(1, 99))?;
            self.players[idx].overall = v;
            changes.push(format!("OVR={v}"));
        }
        if patch.all_attrs_99 {
            for &attr in ALL_34_PLAYER_ATTRS {
                if pt.field(attr).is_ok() {
                    let _ = pt.write_int_live(p, row, attr, 99);
                }
            }
            if pt.field("overallrating").is_ok() {
                let _ = pt.write_int_live(p, row, "overallrating", 99);
                self.players[idx].overall = 99;
            }
            changes.push("34项全能力=99".into());
        }
        if let Some(pot) = patch.potential {
            let v = pt.write_int_live(p, row, "potential", pot.clamp(1, 99))?;
            self.players[idx].potential = v;
            changes.push(format!("POT={v}"));
        }
        if let Some(sm) = patch.skill_moves {
            let v = pt.write_int_live(p, row, "skillmoves", sm.clamp(0, 4))?;
            self.players[idx].skill_moves = v;
            changes.push(format!("花式={}★", v + 1));
        }
        if let Some(wf) = patch.weak_foot {
            let v = pt.write_int_live(p, row, "weakfootabilitytypecode", wf.clamp(1, 5))?;
            self.players[idx].weak_foot = v;
            changes.push(format!("逆足={v}★"));
        }
        if let Some(days) = patch.add_birthdate_days {
            if self.players[idx].birthdate > 0 {
                let next_bd = self.players[idx].birthdate + days;
                let v = pt.write_int_live(p, row, "birthdate", next_bd)?;
                self.players[idx].birthdate = v;
                changes.push(format!("年轻{}岁", days / 365));
            }
        }
        if let Some((ref new_pos, append)) = patch.positions {
            let mut final_pos = if append { self.players[idx].positions.clone() } else { Vec::new() };
            for &pos in new_pos {
                if !final_pos.contains(&pos) && final_pos.len() < db.position_fields.len() {
                    final_pos.push(pos);
                }
            }
            for (slot, fname) in db.position_fields.iter().enumerate() {
                if pt.field(fname).is_ok() {
                    let val = final_pos.get(slot).copied().unwrap_or(-1);
                    let _ = pt.write_int_live(p, row, fname, val);
                }
            }
            self.players[idx].positions = final_pos;
            changes.push(format!("位置={}个", self.players[idx].positions.len()));
        }
        if patch.upgrade_roles_plusplus {
            let cur = self.players[idx].roles;
            let (upgraded_roles, cnt) = upgrade_roles_to_plusplus(&cur);
            for (slot, &fname) in ROLE_FIELDS.iter().enumerate() {
                if upgraded_roles[slot] != cur[slot] && pt.field(fname).is_ok() {
                    let _ = pt.write_int_live(p, row, fname, upgraded_roles[slot]);
                }
            }
            self.players[idx].roles = upgraded_roles;
            let total_pp = self.players[idx].role_plusplus_count();
            if cnt > 0 {
                changes.push(format!("FC IQ角色+→++({cnt}个已升级，现共{total_pp}个++)"));
            } else {
                changes.push(format!("FC IQ角色已全++(共{total_pp}个++)"));
            }
        }
        if let Some(ref bits) = patch.playstyles {
            let (m1, m2) = split_masks(bits);
            let n1 = if patch.replace_playstyles { m1 } else { self.players[idx].trait1 | m1 };
            let n2 = if patch.replace_playstyles { m2 } else { self.players[idx].trait2 | m2 };
            if pt.field(&db.playstyle_field).is_ok() {
                let _ = pt.write_int_live(p, row, &db.playstyle_field, n1 as i32)?;
                self.players[idx].trait1 = n1;
            }
            if pt.field(&db.playstyle_field2).is_ok() {
                let _ = pt.write_int_live(p, row, &db.playstyle_field2, n2 as i32)?;
                self.players[idx].trait2 = n2;
            }
            changes.push(format!("PlayStyles({})", bits.len()));
        }
        if let Some(ref bits) = patch.playstyles_plus {
            let (p1, p2) = split_masks(bits);
            let n1 = if patch.replace_playstyles { p1 } else { self.players[idx].icontrait1 | p1 };
            let n2 = if patch.replace_playstyles { p2 } else { self.players[idx].icontrait2 | p2 };
            if pt.field(&db.playstyle_plus_field).is_ok() {
                let _ = pt.write_int_live(p, row, &db.playstyle_plus_field, n1 as i32)?;
                self.players[idx].icontrait1 = n1;
            }
            if pt.field(&db.playstyle_plus_field2).is_ok() {
                let _ = pt.write_int_live(p, row, &db.playstyle_plus_field2, n2 as i32)?;
                self.players[idx].icontrait2 = n2;
            }
            changes.push(format!("PlayStyle+({})", bits.len()));
        }
        if let (Some(lt), Some(lrow)) = (&self.links_table, self.players[idx].link_row) {
            if let Some(fm) = patch.form {
                if lt.field("form").is_ok() {
                    if let Ok(v) = lt.write_int_live(p, lrow, "form", fm.clamp(0, 5)) {
                        self.players[idx].form = v;
                        changes.push(format!("状态Form={v}/5"));
                    }
                }
            }
            if patch.heal_and_clear_cards {
                if lt.field("injury").is_ok() {
                    let _ = lt.write_int_live(p, lrow, "injury", 0);
                    self.players[idx].injury = 0;
                }
                if lt.field("reds").is_ok() {
                    let _ = lt.write_int_live(p, lrow, "reds", 0);
                }
                if lt.field("yellows").is_ok() {
                    let _ = lt.write_int_live(p, lrow, "yellows", 0);
                }
                changes.push("治愈伤病+清红黄牌".into());
            }
        }

        if patch.form.is_some() || patch.heal_and_clear_cards {
            if let Some(cm) = CareerLiveManagers::resolve(p) {
                let empty_set = HashSet::new();
                let (fc, mc, xpc, fitc, sc, dom_st) = cm.apply_form_morale_heal(
                    p,
                    Some(player_id),
                    None,
                    &empty_set,
                    patch.form,
                    patch.heal_and_clear_cards,
                );
                if fc > 0 || mc > 0 || xpc > 0 || fitc > 0 || sc > 0 {
                    let dom_note = match dom_st {
                        DomRefreshState::RefreshedNow => "/动态箭头能力已重算",
                        DomRefreshState::ArmedPendingUi => "/切阵容页自动重算绿箭头与能力",
                        DomRefreshState::NotTriggered => "",
                    };
                    changes.push(format!(
                        "生涯实时同步(状态:{fc}/士气:{mc}/比赛经验值:{xpc}/体能伤病:{fitc}/停赛:{sc}{dom_note})"
                    ));
                }
            }
        }

        if changes.is_empty() {
            bail!("未勾选任何要写入内存的修改项");
        }
        Ok(format!(
            "已直接写入游戏内存: {} (ID {}) [{}]",
            self.players[idx].name,
            player_id,
            changes.join(", ")
        ))
    }

    /// 生涯模式全队 & 青训 & 俱乐部内存直改 (零 Live Editor 依赖)
    pub fn apply_career_batch(
        &mut self,
        p: &GameProcess,
        cfg: &Config,
        batch: &CareerBatchWrite,
        playstyles: &[u32],
        playstyles_plus: &[u32],
    ) -> Result<String> {
        let mut summary = Vec::new();

        // 1. 我方生涯球队全员批量修改
        let need_squad = batch.team_max_form_and_heal
            || batch.team_anti_aging
            || batch.team_5star_all
            || batch.team_roles_plusplus
            || batch.team_potential_99
            || batch.team_all_99
            || batch.team_apply_playstyles;

        if need_squad {
            let (team_id, team_name) = if let Some(ct) = self.career_team.clone() {
                ct
            } else if let Some(live_tid) = CareerLiveManagers::resolve(p).and_then(|cm| cm.live_career_team_id(p)) {
                let tname = self.team_display_name(live_tid);
                self.career_team = Some((live_tid, tname.clone()));
                (live_tid, tname)
            } else {
                bail!("未检测到生涯模式我方球队 (请先进入生涯存档再操作)");
            };
            let indices: Vec<usize> = self
                .players
                .iter()
                .enumerate()
                .filter(|(_, pl)| pl.team_id == team_id)
                .map(|(i, _)| i)
                .collect();
            let db = &cfg.database;
            let (m1, m2) = split_masks(playstyles);
            let (p1, p2) = split_masks(playstyles_plus);
            let mut team_roles_upgraded = 0usize;

            for &idx in &indices {
                let row = self.players[idx].row_index;
                if batch.team_max_form_and_heal {
                    if let (Some(lt), Some(lrow)) = (&self.links_table, self.players[idx].link_row) {
                        if lt.field("form").is_ok() {
                            let _ = lt.write_int_live(p, lrow, "form", 5);
                            self.players[idx].form = 5;
                        }
                        if lt.field("injury").is_ok() {
                            let _ = lt.write_int_live(p, lrow, "injury", 0);
                            self.players[idx].injury = 0;
                        }
                        if lt.field("reds").is_ok() {
                            let _ = lt.write_int_live(p, lrow, "reds", 0);
                        }
                        if lt.field("yellows").is_ok() {
                            let _ = lt.write_int_live(p, lrow, "yellows", 0);
                        }
                    }
                }
                if batch.team_anti_aging {
                    if self.players[idx].birthdate > 0 && self.players[idx].birthdate < 152500 {
                        let nb = self.players[idx].birthdate + 5 * 365;
                        if let Ok(v) = self.players_table.write_int_live(p, row, "birthdate", nb) {
                            self.players[idx].birthdate = v;
                        }
                    }
                    if self.players[idx].potential < self.players[idx].overall {
                        let ovr = self.players[idx].overall;
                        if let Ok(v) = self.players_table.write_int_live(p, row, "potential", ovr) {
                            self.players[idx].potential = v;
                        }
                    }
                }
                if batch.team_5star_all {
                    if let Ok(v) = self.players_table.write_int_live(p, row, "skillmoves", 4) {
                        self.players[idx].skill_moves = v;
                    }
                    if let Ok(v) = self.players_table.write_int_live(p, row, "weakfootabilitytypecode", 5) {
                        self.players[idx].weak_foot = v;
                    }
                }
                if batch.team_roles_plusplus {
                    let cur = self.players[idx].roles;
                    let (upgraded_roles, cnt) = upgrade_roles_to_plusplus(&cur);
                    if cnt > 0 {
                        for (slot, &fname) in ROLE_FIELDS.iter().enumerate() {
                            if upgraded_roles[slot] != cur[slot] && self.players_table.field(fname).is_ok() {
                                let _ = self.players_table.write_int_live(p, row, fname, upgraded_roles[slot]);
                            }
                        }
                        self.players[idx].roles = upgraded_roles;
                        team_roles_upgraded += cnt;
                    }
                }
                if batch.team_potential_99 {
                    if let Ok(v) = self.players_table.write_int_live(p, row, "potential", 99) {
                        self.players[idx].potential = v;
                    }
                }
                if batch.team_all_99 {
                    for &attr in ALL_34_PLAYER_ATTRS {
                        if self.players_table.field(attr).is_ok() {
                            let _ = self.players_table.write_int_live(p, row, attr, 99);
                        }
                    }
                    if let Ok(v) = self.players_table.write_int_live(p, row, "overallrating", 99) {
                        self.players[idx].overall = v;
                    }
                }
                if batch.team_apply_playstyles {
                    if m1 != 0 && self.players_table.field(&db.playstyle_field).is_ok() {
                        let n1 = self.players[idx].trait1 | m1;
                        let _ = self.players_table.write_int_live(p, row, &db.playstyle_field, n1 as i32);
                        self.players[idx].trait1 = n1;
                    }
                    if m2 != 0 && self.players_table.field(&db.playstyle_field2).is_ok() {
                        let n2 = self.players[idx].trait2 | m2;
                        let _ = self.players_table.write_int_live(p, row, &db.playstyle_field2, n2 as i32);
                        self.players[idx].trait2 = n2;
                    }
                    if p1 != 0 && self.players_table.field(&db.playstyle_plus_field).is_ok() {
                        let n1 = self.players[idx].icontrait1 | p1;
                        let _ = self.players_table.write_int_live(p, row, &db.playstyle_plus_field, n1 as i32);
                        self.players[idx].icontrait1 = n1;
                    }
                    if p2 != 0 && self.players_table.field(&db.playstyle_plus_field2).is_ok() {
                        let n2 = self.players[idx].icontrait2 | p2;
                        let _ = self.players_table.write_int_live(p, row, &db.playstyle_plus_field2, n2 as i32);
                        self.players[idx].icontrait2 = n2;
                    }
                }
            }
            let mut live_note = String::new();
            if batch.team_max_form_and_heal {
                if let Some(cm) = CareerLiveManagers::resolve(p) {
                    let squad_pids: HashSet<u32> = indices.iter().map(|&i| self.players[i].player_id).collect();
                    let (fc, mc, xpc, fitc, sc, dom_st) =
                        cm.apply_form_morale_heal(p, None, Some(team_id), &squad_pids, Some(5), true);
                    let dom_note = match dom_st {
                        DomRefreshState::RefreshedNow => " | 动态总评绿箭头与能力加成已实时重算!",
                        DomRefreshState::ArmedPendingUi => " | 切一下阵容/球队管理页即刻刷新绿箭头与能力加成!",
                        DomRefreshState::NotTriggered => " | (切一下阵容页即刷新)",
                    };
                    live_note = format!(
                        " | 生涯实时状态火热={fc}人, 士气极佳={mc}人, 比赛经验值极佳={xpc}人, 满体能治愈={fitc}人, 清牌={sc}条{dom_note}"
                    );
                } else {
                    live_note = " | ⚠️ 未检测到实时生涯管理器(请确认已进入生涯模式主界面)".into();
                }
            }
            let roles_note = if batch.team_roles_plusplus {
                format!(" | 角色+→++已升级={team_roles_upgraded}项")
            } else {
                String::new()
            };
            summary.push(format!(
                "{team_name} 全队 {} 人已直接写入内存{roles_note}{live_note}",
                indices.len()
            ));
        }

        // 2. 青训学院全员潜力 99 (career_youthplayers + players)
        if batch.youth_potential_99 {
            let yset: HashSet<u32> = self.youth_player_ids.iter().copied().collect();
            let mut ycnt = 0usize;
            for pl in &mut self.players {
                if yset.contains(&pl.player_id) {
                    if let Ok(v) = self.players_table.write_int_live(p, pl.row_index, "potential", 99) {
                        pl.potential = v;
                        ycnt += 1;
                    }
                }
            }
            if let Some(ref yt) = self.youth_table {
                for r in 0..yt.total_records {
                    if yt.field("potentialvariance").is_ok() {
                        let _ = yt.write_int_live(p, r, "potentialvariance", 0);
                    }
                    if yt.field("swinglowpotential").is_ok() {
                        let _ = yt.write_int_live(p, r, "swinglowpotential", 0);
                    }
                }
            }
            summary.push(format!("青训学院 {ycnt} 人潜力已拉满 99"));
        }

        // 3. 俱乐部估值 / 盈利 / 青训评级拉满 (teams)
        if batch.boost_club_rating {
            if let (Some((tid, tname)), Some(ref tt)) = (&self.career_team, &self.teams_table) {
                if let Some(&trow) = self.team_rows.get(tid) {
                    if tt.field("clubworth").is_ok() {
                        let _ = tt.write_int_live(p, trow, "clubworth", 9_999_999);
                    }
                    if tt.field("profitability").is_ok() {
                        let _ = tt.write_int_live(p, trow, "profitability", 10);
                    }
                    if tt.field("youthdevelopment").is_ok() {
                        let _ = tt.write_int_live(p, trow, "youthdevelopment", 10);
                    }
                    summary.push(format!("{tname} 俱乐部估值/盈利/青训评级已拉满"));
                }
            }
        }

        if summary.is_empty() {
            bail!("请先勾选至少一项生涯强化选项");
        }
        Ok(summary.join(" | "))
    }

    /// TDB 内存批量球员转会 (同步更新 teamplayerlinks + cm_teamsheets / teamsheets / default_teamsheets 三张排兵布阵表 + playerloans + 合同防到期保护，支持一键无损撤销)
    pub fn batch_transfer_players(
        &mut self,
        p: &GameProcess,
        player_ids: &[u32],
        target_team_id: i32,
    ) -> Result<String> {
        if player_ids.is_empty() {
            bail!("请先勾选至少一名要转会的球员");
        }
        if target_team_id <= 0 {
            bail!("无效的目标球队 ID: {target_team_id}");
        }
        let lt = self
            .links_table
            .as_ref()
            .ok_or_else(|| anyhow!("内存 TDB 未加载 teamplayerlinks 表，无法执行转会"))?;
        if lt.field("teamid").is_err() {
            bail!("teamplayerlinks 缺少 teamid 字段");
        }

        let target_team_name = self.team_display_name(target_team_id);
        let is_to_fa = target_team_id == FREE_AGENTS_TEAM_ID;

        // 去重并保持顺序
        let mut unique_pids = Vec::with_capacity(player_ids.len());
        let mut seen = HashSet::with_capacity(player_ids.len());
        for &pid in player_ids {
            if seen.insert(pid) {
                unique_pids.push(pid);
            }
        }

        // 读取目标球队已占用的球衣号码，避免撞号
        let mut used_jerseys: HashSet<i32> = HashSet::new();
        if !is_to_fa {
            if let (Ok(f_tid), Ok(f_jn), Ok(lbuf)) = (lt.field("teamid"), lt.field("jerseynumber"), lt.read_all_rows(p)) {
                for r in 0..lt.total_records {
                    if TdbTable::get_int_local(&lbuf, lt.record_size, r, f_tid) == target_team_id {
                        let jn = TdbTable::get_int_local(&lbuf, lt.record_size, r, f_jn);
                        if (1..=99).contains(&jn) {
                            used_jerseys.insert(jn);
                        }
                    }
                }
            }
        }

        // 建立 cm_teamsheets / teamsheets / default_teamsheets 三张阵型表的 teamid -> rows 索引
        let build_sheet_index = |tbl: Option<&TdbTable>| -> HashMap<i32, Vec<usize>> {
            let mut map: HashMap<i32, Vec<usize>> = HashMap::new();
            if let Some(t) = tbl {
                if let (Ok(f_tid), Ok(buf)) = (t.field("teamid"), t.read_all_rows(p)) {
                    for r in 0..t.total_records {
                        let tid = TdbTable::get_int_local(&buf, t.record_size, r, f_tid);
                        if tid > 0 {
                            map.entry(tid).or_default().push(r);
                        }
                    }
                }
            }
            map
        };
        let cm_sheet_map = build_sheet_index(self.cm_teamsheets_table.as_ref());
        let custom_sheet_map = build_sheet_index(self.teamsheets_table.as_ref());
        let def_sheet_map = build_sheet_index(self.default_teamsheets_table.as_ref());

        // 建立 playerloans 的 playerid -> rows 索引
        let mut loan_map: HashMap<u32, Vec<usize>> = HashMap::new();
        if let Some(ref loans) = self.loans_table {
            if let (Ok(f_pid), Ok(buf)) = (loans.field("playerid"), loans.read_all_rows(p)) {
                for r in 0..loans.total_records {
                    let pid = TdbTable::get_int_local(&buf, loans.record_size, r, f_pid);
                    if pid > 0 {
                        loan_map.entry(pid as u32).or_default().push(r);
                    }
                }
            }
        }

        // 原始行字节快照容器 (同一行只快照第一次修改前的原值，确保无损撤销)
        let mut snap_links: HashMap<usize, Vec<u8>> = HashMap::new();
        let mut snap_players: HashMap<usize, Vec<u8>> = HashMap::new();
        let mut snap_cm_sheets: HashMap<usize, Vec<u8>> = HashMap::new();
        let mut snap_sheets: HashMap<usize, Vec<u8>> = HashMap::new();
        let mut snap_def_sheets: HashMap<usize, Vec<u8>> = HashMap::new();
        let mut snap_loans: HashMap<usize, Vec<u8>> = HashMap::new();

        let snapshot_row = |tbl: &TdbTable, row: usize, store: &mut HashMap<usize, Vec<u8>>| -> Result<()> {
            if !store.contains_key(&row) {
                let mut raw = vec![0u8; tbl.record_size];
                p.read_bytes(tbl.record_buf_addr + row * tbl.record_size, &mut raw)?;
                store.insert(row, raw);
            }
            Ok(())
        };

        let slot_names: [String; 52] = std::array::from_fn(|i| format!("playerid{i}"));

        // 从排兵布阵表移除球员：若原在首发 0..10，则用替补/储备最后一位顶替，防止首发出现 -1 空洞
        let remove_from_sheet = |tbl: &TdbTable,
                                 row: usize,
                                 pid_i32: i32,
                                 store: &mut HashMap<usize, Vec<u8>>| {
            let mut slots = [-1i32; 52];
            let mut found_idx = None;
            let mut row_buf = vec![0u8; tbl.record_size + 8];
            if p.read_bytes(tbl.record_buf_addr + row * tbl.record_size, &mut row_buf[..tbl.record_size])
                .is_err()
            {
                return;
            }
            for i in 0..52 {
                if let Ok(f) = tbl.field(&slot_names[i]) {
                    let v = TdbTable::get_int_local(&row_buf, tbl.record_size, 0, f);
                    slots[i] = v;
                    if v == pid_i32 && found_idx.is_none() {
                        found_idx = Some(i);
                    }
                }
            }
            let Some(pos) = found_idx else { return };
            if snapshot_row(tbl, row, store).is_err() {
                return;
            }
            if pos < 11 {
                if let Some(sub_idx) = (11..52).rev().find(|&j| slots[j] > 0) {
                    let sub_pid = slots[sub_idx];
                    let _ = tbl.write_int_live(p, row, &slot_names[pos], sub_pid);
                    let _ = tbl.write_int_live(p, row, &slot_names[sub_idx], -1);
                    return;
                }
            }
            let _ = tbl.write_int_live(p, row, &slot_names[pos], -1);
        };

        // 向目标球队排兵布阵表首个空位写入球员，返回 true=已加入/已在表中, false=52格已满
        let add_to_sheet = |tbl: &TdbTable,
                            row: usize,
                            pid_i32: i32,
                            store: &mut HashMap<usize, Vec<u8>>|
         -> bool {
            let mut row_buf = vec![0u8; tbl.record_size + 8];
            if p.read_bytes(tbl.record_buf_addr + row * tbl.record_size, &mut row_buf[..tbl.record_size])
                .is_err()
            {
                return false;
            }
            let mut first_empty = None;
            for i in 0..52 {
                if let Ok(f) = tbl.field(&slot_names[i]) {
                    let v = TdbTable::get_int_local(&row_buf, tbl.record_size, 0, f);
                    if v == pid_i32 {
                        return true;
                    }
                    if v <= 0 && first_empty.is_none() {
                        first_empty = Some(i);
                    }
                }
            }
            let Some(slot) = first_empty else { return false };
            if snapshot_row(tbl, row, store).is_err() {
                return false;
            }
            tbl.write_int_live(p, row, &slot_names[slot], pid_i32).is_ok()
        };

        let pick_free_jersey = |used: &mut HashSet<i32>| -> i32 {
            for jn in 1..=99 {
                if used.insert(jn) {
                    return jn;
                }
            }
            99
        };

        // 建立 player_id -> catalog idx 查找表
        let pid_to_idx: HashMap<u32, usize> = self
            .players
            .iter()
            .enumerate()
            .map(|(i, pl)| (pl.player_id, i))
            .collect();

        let career_tid = self.career_team.as_ref().map(|(tid, _)| *tid);
        let mut player_meta = Vec::new();
        let mut transferred = 0usize;
        let mut skipped_same = 0usize;
        let mut skipped_no_link = 0usize;
        let mut loans_cleared = 0usize;
        let mut cm_full = 0usize;
        let mut touched_career_team = false;

        for pid in unique_pids {
            let Some(&idx) = pid_to_idx.get(&pid) else {
                continue;
            };
            let old_tid = self.players[idx].team_id;
            if old_tid == target_team_id {
                skipped_same += 1;
                continue;
            }
            let Some(lrow) = self.players[idx].link_row else {
                skipped_no_link += 1;
                continue;
            };

            // 1. 修改 teamplayerlinks (teamid + position=29 储备席 + 唯一球衣号)
            let lt = self.links_table.as_ref().unwrap();
            snapshot_row(lt, lrow, &mut snap_links)?;
            lt.write_int_live(p, lrow, "teamid", target_team_id)?;
            if lt.field("position").is_ok() {
                let _ = lt.write_int_live(p, lrow, "position", 29);
            }
            if lt.field("jerseynumber").is_ok() {
                let jn = if is_to_fa { 99 } else { pick_free_jersey(&mut used_jerseys) };
                let _ = lt.write_int_live(p, lrow, "jerseynumber", jn);
            }

            // 2. 加入俱乐部时的合同防到期/防退役保护
            if !is_to_fa {
                let prow = self.players[idx].row_index;
                let pt = &self.players_table;
                let mut pbuf = vec![0u8; pt.record_size + 8];
                if p.read_bytes(pt.record_buf_addr + prow * pt.record_size, &mut pbuf[..pt.record_size])
                    .is_ok()
                {
                    let cur_cvu = pt
                        .field("contractvaliduntil")
                        .ok()
                        .map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, 0, f));
                    let cur_ret = pt
                        .field("isretiring")
                        .ok()
                        .map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, 0, f));
                    let cur_wage = pt
                        .field("wage")
                        .ok()
                        .map(|f| TdbTable::get_int_local(&pbuf, pt.record_size, 0, f));
                    let need_cvu = cur_cvu.is_some_and(|v| v < 2030);
                    let need_ret = cur_ret.is_some_and(|v| v != 0);
                    let need_wage = cur_wage.is_some_and(|v| v <= 0);
                    if need_cvu || need_ret || need_wage {
                        let _ = snapshot_row(pt, prow, &mut snap_players);
                        if need_cvu {
                            let _ = pt.write_int_live(p, prow, "contractvaliduntil", 2031);
                        }
                        if need_ret {
                            let _ = pt.write_int_live(p, prow, "isretiring", 0);
                        }
                        if need_wage {
                            let _ = pt.write_int_live(p, prow, "wage", 5000);
                        }
                    }
                }
            }

            // 3. 清除可能存在的租借关系 (playerloans)，防止赛季末被原母队召回
            if let (Some(loans), Some(rows)) = (self.loans_table.as_ref(), loan_map.get(&pid)) {
                for &r in rows {
                    if snapshot_row(loans, r, &mut snap_loans).is_ok() {
                        let _ = loans.write_int_live(p, r, "playerid", -1);
                        if loans.field("teamidloanedfrom").is_ok() {
                            let _ = loans.write_int_live(p, r, "teamidloanedfrom", -1);
                        }
                        loans_cleared += 1;
                    }
                }
            }

            // 4. 同步更新 cm_teamsheets、teamsheets 与 default_teamsheets 三张排兵布阵表
            let pid_i32 = pid as i32;
            if let Some(cm) = self.cm_teamsheets_table.as_ref() {
                if let Some(old_rows) = cm_sheet_map.get(&old_tid) {
                    for &r in old_rows {
                        remove_from_sheet(cm, r, pid_i32, &mut snap_cm_sheets);
                    }
                }
                if !is_to_fa {
                    if let Some(new_rows) = cm_sheet_map.get(&target_team_id) {
                        for &r in new_rows {
                            if !add_to_sheet(cm, r, pid_i32, &mut snap_cm_sheets) {
                                cm_full += 1;
                            }
                        }
                    }
                }
            }
            if let Some(ts) = self.teamsheets_table.as_ref() {
                if let Some(old_rows) = custom_sheet_map.get(&old_tid) {
                    for &r in old_rows {
                        remove_from_sheet(ts, r, pid_i32, &mut snap_sheets);
                    }
                }
                if !is_to_fa {
                    if let Some(new_rows) = custom_sheet_map.get(&target_team_id) {
                        for &r in new_rows {
                            let _ = add_to_sheet(ts, r, pid_i32, &mut snap_sheets);
                        }
                    }
                }
            }
            if let Some(def) = self.default_teamsheets_table.as_ref() {
                if let Some(old_rows) = def_sheet_map.get(&old_tid) {
                    for &r in old_rows {
                        remove_from_sheet(def, r, pid_i32, &mut snap_def_sheets);
                    }
                }
                if !is_to_fa {
                    if let Some(new_rows) = def_sheet_map.get(&target_team_id) {
                        for &r in new_rows {
                            let _ = add_to_sheet(def, r, pid_i32, &mut snap_def_sheets);
                        }
                    }
                }
            }

            // 5. 更新本地内存球员目录状态
            let old_team_name = self.players[idx].team_name.clone();
            player_meta.push((idx, old_tid, old_team_name));
            self.players[idx].team_id = target_team_id;
            self.players[idx].team_name = target_team_name.clone();
            self.players[idx].search_key = if is_to_fa {
                format!(
                    "{} {} 自由球员 free agents {}",
                    self.players[idx].name.to_lowercase(),
                    self.players[idx].origin.search_tag(),
                    pid
                )
            } else {
                format!(
                    "{} {} {} {}",
                    self.players[idx].name.to_lowercase(),
                    self.players[idx].origin.search_tag(),
                    target_team_name.to_lowercase(),
                    pid
                )
            };

            if career_tid == Some(target_team_id) || career_tid == Some(old_tid) {
                touched_career_team = true;
            }
            transferred += 1;
        }

        if transferred == 0 {
            let mut reasons = Vec::new();
            if skipped_same > 0 {
                reasons.push(format!("{skipped_same} 人已在 {target_team_name}"));
            }
            if skipped_no_link > 0 {
                reasons.push(format!("{skipped_no_link} 人缺少 teamplayerlinks 俱乐部链接"));
            }
            bail!(
                "本次没有可执行的转会 ({})",
                if reasons.is_empty() { "未匹配到有效球员".into() } else { reasons.join("，") }
            );
        }

        self.last_transfer_undo = Some(TransferBatchUndo {
            link_rows: snap_links.into_iter().collect(),
            player_rows: snap_players.into_iter().collect(),
            cm_sheet_rows: snap_cm_sheets.into_iter().collect(),
            sheet_rows: snap_sheets.into_iter().collect(),
            def_sheet_rows: snap_def_sheets.into_iter().collect(),
            loan_rows: snap_loans.into_iter().collect(),
            player_meta,
            target_team_name: target_team_name.clone(),
            transferred_count: transferred,
            touched_career_team,
        });

        if touched_career_team {
            let _ = CareerLiveManagers::trigger_dom_refresh(p);
        }

        // 6. 关键：原位重建 teamplayerlinks 与 playerloans 的红黑树索引，让游戏内阵容/球队管理立即查到新转会球员！
        let mut idx_note = String::new();
        if let Some(lt) = self.links_table.as_ref() {
            match lt.rebuild_rb_index(p, &["teamid", "playerid"]) {
                Ok(n) if n > 0 => idx_note = format!("已同步重建球队索引({n}节点)"),
                Ok(_) => {}
                Err(e) => idx_note = format!("⚠️ 索引同步失败: {e}"),
            }
        }
        if loans_cleared > 0 {
            if let Some(loans) = self.loans_table.as_ref() {
                let _ = loans.rebuild_rb_index(p, &["playerid"]);
            }
        }

        let mut notes = Vec::new();
        if !idx_note.is_empty() {
            notes.push(idx_note);
        }
        if skipped_same > 0 {
            notes.push(format!("跳过已在目标队 {skipped_same} 人"));
        }
        if skipped_no_link > 0 {
            notes.push(format!("无链接跳过 {skipped_no_link} 人"));
        }
        if loans_cleared > 0 {
            notes.push(format!("已清除租借 {loans_cleared} 条"));
        }
        if cm_full > 0 {
            notes.push(format!("⚠️ 排兵布阵表(52格)已满，{cm_full} 人仅写入球队名单"));
        }
        let extra = if notes.is_empty() {
            String::new()
        } else {
            format!(" [{}]", notes.join(" | "))
        };
        Ok(format!(
            "🚚 批量转会成功！已将 {transferred} 名球员转会至 {target_team_name} (ID {target_team_id}){extra} — 切换阵容/球队管理页即可刷新显示，支持一键撤销"
        ))
    }

    /// 手动重建 teamplayerlinks 与 playerloans 的 TDB 内存红黑树索引
    pub fn rebuild_transfer_indexes(&self, p: &GameProcess) -> Result<String> {
        let mut parts = Vec::new();
        if let Some(lt) = self.links_table.as_ref() {
            let n = lt.rebuild_rb_index(p, &["teamid", "playerid"])?;
            if n > 0 {
                parts.push(format!("teamplayerlinks({n}节点)"));
            }
        }
        if let Some(loans) = self.loans_table.as_ref() {
            let n = loans.rebuild_rb_index(p, &["playerid"])?;
            if n > 0 {
                parts.push(format!("playerloans({n}节点)"));
            }
        }
        if parts.is_empty() {
            return Ok("当前 TDB 表无需重建索引".into());
        }
        let _ = CareerLiveManagers::trigger_dom_refresh(p);
        Ok(format!(
            "🔧 已重建内存 TDB 红黑树索引 [{}] — 游戏内切换一下阵容/球队管理页即可立刻看到全部转会球员！",
            parts.join(", ")
        ))
    }

    /// 一键无损撤销上一次 TDB 批量转会
    pub fn undo_last_transfer_batch(&mut self, p: &GameProcess) -> Result<String> {
        let undo = self
            .last_transfer_undo
            .take()
            .ok_or_else(|| anyhow!("当前没有可撤销的批量转会记录"))?;

        let restore_rows = |tbl: Option<&TdbTable>, rows: &[(usize, Vec<u8>)]| {
            if let Some(t) = tbl {
                for (row, bytes) in rows {
                    let _ = p.write_bytes(t.record_buf_addr + row * t.record_size, bytes);
                }
            }
        };
        restore_rows(self.links_table.as_ref(), &undo.link_rows);
        restore_rows(Some(&self.players_table), &undo.player_rows);
        restore_rows(self.cm_teamsheets_table.as_ref(), &undo.cm_sheet_rows);
        restore_rows(self.teamsheets_table.as_ref(), &undo.sheet_rows);
        restore_rows(self.default_teamsheets_table.as_ref(), &undo.def_sheet_rows);
        restore_rows(self.loans_table.as_ref(), &undo.loan_rows);

        if let Some(lt) = self.links_table.as_ref() {
            let _ = lt.rebuild_rb_index(p, &["teamid", "playerid"]);
        }
        if !undo.loan_rows.is_empty() {
            if let Some(loans) = self.loans_table.as_ref() {
                let _ = loans.rebuild_rb_index(p, &["playerid"]);
            }
        }

        for (idx, old_tid, old_team_name) in undo.player_meta {
            if let Some(pl) = self.players.get_mut(idx) {
                pl.team_id = old_tid;
                pl.team_name = old_team_name.clone();
                pl.search_key = if old_tid == FREE_AGENTS_TEAM_ID || old_tid == 0 {
                    format!(
                        "{} {} 自由球员 free agents {}",
                        pl.name.to_lowercase(),
                        pl.origin.search_tag(),
                        pl.player_id
                    )
                } else {
                    format!(
                        "{} {} {} {}",
                        pl.name.to_lowercase(),
                        pl.origin.search_tag(),
                        old_team_name.to_lowercase(),
                        pl.player_id
                    )
                };
            }
        }
        if undo.touched_career_team {
            let _ = CareerLiveManagers::trigger_dom_refresh(p);
        }
        Ok(format!(
            "↩ 已无损撤销上次批量转会（共 {} 名球员已恢复至转会至 {} 前的原俱乐部、球衣号、排兵布阵表与租借状态）",
            undo.transferred_count, undo.target_team_name
        ))
    }
}

/// 解码 EA TDB 字节级 Huffman 压缩字符串
fn decode_huffman_string(pool: &[u8], off: usize) -> String {
    if off == 0xFFFF_FFFF || off >= pool.len() {
        return String::new();
    }
    let out_len = pool[off] as usize;
    if out_len == 0 || out_len > 128 {
        return String::new();
    }
    let pos = off + 1;
    let mut bit_idx = 0usize;
    let mut out = Vec::with_capacity(out_len);
    for _ in 0..out_len {
        let mut node = 0usize;
        let mut ok = false;
        for _ in 0..64 {
            let byte_pos = pos + (bit_idx >> 3);
            if byte_pos >= pool.len() {
                break;
            }
            let bit = ((pool[byte_pos] >> (7 - (bit_idx & 7))) & 1) as usize;
            bit_idx += 1;
            let entry_off = node * 4 + bit * 2;
            if entry_off + 1 >= pool.len() {
                break;
            }
            let lo = pool[entry_off];
            let hi = pool[entry_off + 1];
            if lo == 0 {
                if hi != 0 {
                    out.push(hi);
                }
                ok = true;
                break;
            } else {
                node = (lo as usize) | ((hi as usize) << 8);
            }
        }
        if !ok {
            break;
        }
    }
    String::from_utf8_lossy(&out).trim().to_string()
}

fn split_masks(bits: &[u32]) -> (u32, u32) {
    let mut m1 = 0u32;
    let mut m2 = 0u32;
    for &b in bits {
        if b < 30 {
            m1 |= 1u32 << b;
        } else if b < 60 {
            m2 |= 1u32 << (b - 30);
        }
    }
    (m1, m2)
}
