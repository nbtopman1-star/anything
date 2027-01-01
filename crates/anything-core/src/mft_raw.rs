//! 直接读取 NTFS 卷的原始 $MFT 数据流并解析 FILE 记录。
//!
//! 与 `FSCTL_ENUM_USN_DATA`（每条 MFT 记录只返回一个名字）不同，这里解析记录内
//! 全部 `$FILE_NAME` 属性，能拿到硬链接的所有名字（WinSxS、WindowsApps、微信文件等），
//! 与 Everything 的覆盖范围一致。

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::fs::FileExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};

use windows_sys::Win32::Foundation::{
    GetLastError, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

use crate::mft::MftError;

const FSCTL_GET_NTFS_VOLUME_DATA: u32 = 0x0009_0064;

const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_END: u32 = 0xFFFF_FFFF;

/// `NTFS_VOLUME_DATA_BUFFER`（96 字节）
#[repr(C)]
#[derive(Default)]
struct NtfsVolumeData {
    volume_serial_number: i64,
    number_sectors: i64,
    total_clusters: i64,
    free_clusters: i64,
    total_reserved: i64,
    bytes_per_sector: u32,
    bytes_per_cluster: u32,
    bytes_per_file_record_segment: u32,
    clusters_per_file_record_segment: u32,
    mft_valid_data_length: i64,
    mft_start_lcn: i64,
    mft2_start_lcn: i64,
    mft_zone_start: i64,
    mft_zone_end: i64,
}

pub struct RawMftStats {
    pub records_total: u64,
    pub records_in_use: u64,
    pub names_emitted: u64,
    pub bytes_read: u64,
    pub bad_sig: u64,
    pub bad_fixup: u64,
    pub not_in_use: u64,
    pub extension_records: u64,
    pub extension_names: u64,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open_volume(drive: char) -> Result<HANDLE, MftError> {
    let path = wide(&format!("\\\\.\\{}:", drive));
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
    let h = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            share,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if h != INVALID_HANDLE_VALUE {
        return Ok(h);
    }
    let h = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_READ,
            share,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        let code = unsafe { GetLastError() };
        return Err(MftError {
            drive,
            code,
            context: "CreateFileW(卷句柄，需要管理员权限)",
        });
    }
    Ok(h)
}

fn err(drive: char, code: u32, context: &'static str) -> MftError {
    MftError {
        drive,
        code,
        context,
    }
}

fn get_volume_data(drive: char, handle: HANDLE) -> Result<NtfsVolumeData, MftError> {
    let mut vd = NtfsVolumeData::default();
    let mut returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_GET_NTFS_VOLUME_DATA,
            std::ptr::null(),
            0,
            &mut vd as *mut _ as *mut c_void,
            std::mem::size_of::<NtfsVolumeData>() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        let code = unsafe { GetLastError() };
        return Err(err(drive, code, "DeviceIoControl(FSCTL_GET_NTFS_VOLUME_DATA)"));
    }
    if (returned as usize) < std::mem::size_of::<NtfsVolumeData>() {
        return Err(err(drive, 0, "NTFS_VOLUME_DATA_BUFFER 返回长度不足"));
    }
    Ok(vd)
}

fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "读取卷时提前到达末尾",
            ));
        }
        offset += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

/// 解析非驻留属性的数据运行列表（mapping pairs）。返回 (LCN, 簇数) 列表，跳过稀疏段。
fn parse_runlist(data: &[u8]) -> Vec<(u64, u64)> {
    let mut runs = Vec::new();
    let mut i = 0usize;
    let mut prev_lcn: i64 = 0;
    while i < data.len() {
        let header = data[i];
        if header == 0 {
            break;
        }
        let len_size = (header & 0x0F) as usize;
        let off_size = (header >> 4) as usize;
        i += 1;
        if len_size == 0 || len_size > 8 || off_size > 8 || i + len_size + off_size > data.len() {
            break;
        }
        let mut length: u64 = 0;
        for k in 0..len_size {
            length |= (data[i + k] as u64) << (8 * k);
        }
        i += len_size;
        if off_size > 0 {
            let mut raw: u64 = 0;
            for k in 0..off_size {
                raw |= (data[i + k] as u64) << (8 * k);
            }
            let shift = 64 - 8 * off_size;
            let delta = ((raw << shift) as i64) >> shift;
            i += off_size;
            prev_lcn += delta;
            if prev_lcn >= 0 {
                runs.push((prev_lcn as u64, length));
            }
        } else {
            // 稀疏段：在 $MFT 中不应出现，忽略
        }
    }
    runs
}

/// 应用 USA（Update Sequence Array）修复，返回是否成功。
fn apply_fixup(rec: &mut [u8], bytes_per_sector: usize) -> bool {
    if rec.len() < 48 || bytes_per_sector < 2 {
        return false;
    }
    let usa_offset = u16::from_le_bytes([rec[4], rec[5]]) as usize;
    let usa_count = u16::from_le_bytes([rec[6], rec[7]]) as usize;
    if usa_count == 0 || usa_offset + usa_count * 2 > rec.len() {
        return false;
    }
    let usn = [rec[usa_offset], rec[usa_offset + 1]];
    for i in 1..usa_count {
        let pos = i * bytes_per_sector - 2;
        if pos + 2 > rec.len() {
            return false;
        }
        if rec[pos] != usn[0] || rec[pos + 1] != usn[1] {
            return false; // 修复校验失败：记录损坏
        }
        let src = usa_offset + i * 2;
        rec[pos] = rec[src];
        rec[pos + 1] = rec[src + 1];
    }
    true
}

enum RecordParse {
    BadSig,
    BadFixup,
    Parsed {
        sequence: u16,
        in_use: bool,
        base_ref_full: u64,
        names: Vec<(u64, u32, Vec<u16>)>,
    },
}

/// 解析一条 FILE 记录。文件名属性为 (父 FRN, 文件属性, 文件名 UTF-16)。
fn parse_file_record(rec: &mut [u8], bytes_per_sector: usize) -> RecordParse {
    if rec.len() < 48 || &rec[0..4] != b"FILE" {
        return RecordParse::BadSig;
    }
    if !apply_fixup(rec, bytes_per_sector) {
        return RecordParse::BadFixup;
    }
    let sequence = u16::from_le_bytes([rec[0x10], rec[0x11]]);
    let flags = u16::from_le_bytes([rec[0x16], rec[0x17]]);
    let in_use = flags & 0x0001 != 0;
    // 扩展记录的 base record 引用（低 48 位记录号 + 高 16 位序列号），为 0 表示基记录
    let base_ref_full = u64::from_le_bytes(rec[0x20..0x28].try_into().unwrap());
    let mut names = Vec::new();
    if in_use {
        let first_attr = u16::from_le_bytes([rec[0x14], rec[0x15]]) as usize;
        let mut off = first_attr;
        while off + 16 <= rec.len() {
            let attr_type = u32::from_le_bytes(rec[off..off + 4].try_into().unwrap());
            if attr_type == ATTR_END {
                break;
            }
            let attr_len = u32::from_le_bytes(rec[off + 4..off + 8].try_into().unwrap()) as usize;
            if attr_len < 16 || off + attr_len > rec.len() {
                break;
            }
            if attr_type == ATTR_FILE_NAME && rec[off + 8] == 0 {
                // 驻留属性
                let val_len =
                    u32::from_le_bytes(rec[off + 0x10..off + 0x14].try_into().unwrap()) as usize;
                let val_off = u16::from_le_bytes([rec[off + 0x14], rec[off + 0x15]]) as usize;
                if val_len >= 66 && val_off + val_len <= attr_len {
                    let v = &rec[off + val_off..off + val_off + val_len];
                    let parent = u64::from_le_bytes(v[0..8].try_into().unwrap());
                    let attrs_raw = u32::from_le_bytes(v[56..60].try_into().unwrap());
                    // $FILE_NAME 里目录标志是 0x1000_0000（I30 索引存在），归一化为
                    // FILE_ATTRIBUTE_DIRECTORY (0x10)，与 USN 记录保持一致
                    let mut attrs = attrs_raw & 0xFFFF;
                    if attrs_raw & 0x1000_0000 != 0 {
                        attrs |= 0x10;
                    }
                    let name_len = v[64] as usize;
                    let namespace = v[65];
                    if 66 + name_len * 2 <= v.len() && namespace != 2 {
                        // 跳过 DOS 8.3 短名（namespace 2）
                        let mut name = Vec::with_capacity(name_len);
                        for k in 0..name_len {
                            let p = 66 + k * 2;
                            name.push(u16::from_le_bytes([v[p], v[p + 1]]));
                        }
                        names.push((parent, attrs, name));
                    }
                }
            }
            off += attr_len;
        }
    }
    RecordParse::Parsed {
        sequence,
        in_use,
        base_ref_full,
        names,
    }
}

/// 读取并解析卷的整个 $MFT。回调参数：完整 FRN、父 FRN、文件属性、UTF-16 文件名。
pub fn read_mft<F>(drive: char, mut on_name: F) -> Result<RawMftStats, MftError>
where
    F: FnMut(u64, u64, u32, &[u16]),
{
    let handle = open_volume(drive)?;
    // 由 File 接管句柄所有权，出错时也会自动关闭
    let file = unsafe { File::from_raw_handle(handle as std::os::windows::io::RawHandle) };
    read_mft_inner(drive, &file, &mut on_name)
}

fn read_mft_inner<F>(drive: char, file: &File, on_name: &mut F) -> Result<RawMftStats, MftError>
where
    F: FnMut(u64, u64, u32, &[u16]),
{
    let handle = file.as_raw_handle() as HANDLE;
    let vd = get_volume_data(drive, handle)?;
    let bytes_per_sector = vd.bytes_per_sector as usize;
    let bytes_per_cluster = vd.bytes_per_cluster as usize;
    let rec_size = vd.bytes_per_file_record_segment as usize;
    let mft_len = vd.mft_valid_data_length as u64;
    if bytes_per_sector < 512
        || bytes_per_cluster == 0
        || rec_size < 512
        || rec_size > bytes_per_cluster
        || rec_size % bytes_per_sector != 0
        || mft_len == 0
    {
        return Err(err(drive, 0, "NTFS 卷参数异常"));
    }

    // 读取 MFT 记录 0（$MFT 自身），取出 $DATA 的 runlist
    let mut rec0: Vec<u64> = vec![0u64; rec_size / 8];
    let rec0_bytes = unsafe {
        std::slice::from_raw_parts_mut(rec0.as_mut_ptr() as *mut u8, rec_size)
    };
    read_exact_at(file, vd.mft_start_lcn as u64 * bytes_per_cluster as u64, rec0_bytes)
        .map_err(|e| err(drive, e.raw_os_error().unwrap_or(0) as u32, "读取 $MFT 记录 0 失败"))?;
    if &rec0_bytes[0..4] != b"FILE" || !apply_fixup(rec0_bytes, bytes_per_sector) {
        return Err(err(drive, 0, "$MFT 记录 0 校验失败"));
    }
    let first_attr = u16::from_le_bytes([rec0_bytes[0x14], rec0_bytes[0x15]]) as usize;
    let mut runs: Vec<(u64, u64)> = Vec::new();
    let mut off = first_attr;
    while off + 16 <= rec0_bytes.len() {
        let attr_type = u32::from_le_bytes(rec0_bytes[off..off + 4].try_into().unwrap());
        if attr_type == ATTR_END {
            break;
        }
        let attr_len = u32::from_le_bytes(rec0_bytes[off + 4..off + 8].try_into().unwrap()) as usize;
        if attr_len < 16 || off + attr_len > rec0_bytes.len() {
            break;
        }
        // 无名 $DATA（type 0x80，name_len == 0）且非驻留
        if attr_type == 0x80 && rec0_bytes[off + 9] == 0 && rec0_bytes[off + 8] != 0 {
            let run_off = u16::from_le_bytes([rec0_bytes[off + 0x20], rec0_bytes[off + 0x21]]) as usize;
            if run_off < attr_len {
                runs.extend(parse_runlist(&rec0_bytes[off + run_off..off + attr_len]));
            }
        }
        off += attr_len;
    }
    if runs.is_empty() {
        return Err(err(drive, 0, "$MFT 的 $DATA 运行列表为空"));
    }
    let run_count = runs.len();

    let mut stats = RawMftStats {
        records_total: 0,
        records_in_use: 0,
        names_emitted: 0,
        bytes_read: 0,
        bad_sig: 0,
        bad_fixup: 0,
        not_in_use: 0,
        extension_records: 0,
        extension_names: 0,
    };
    let debug = std::env::var_os("ANYTHING_DEBUG").is_some();
    let debug_recs: Vec<u64> = std::env::var("ANYTHING_DEBUG_REC")
        .ok()
        .map(|s| {
            s.split(',')
                .filter_map(|x| x.trim().parse::<u64>().ok())
                .collect()
        })
        .unwrap_or_default();

    // 分块读取 $MFT 数据流：块大小取 rec_size 与 4MiB 的最小公倍数级别，保证记录不跨块
    let chunk_bytes = (4usize << 20) / rec_size * rec_size;
    let mut buf: Vec<u64> = vec![0u64; chunk_bytes / 8];

    let mut mft_offset: u64 = 0; // $MFT 数据流内的字节偏移（= 记录号 * rec_size）
    for (lcn, clusters) in runs {
        let mut run_bytes = clusters.saturating_mul(bytes_per_cluster as u64);
        if mft_offset >= mft_len {
            break;
        }
        if mft_offset + run_bytes > mft_len {
            run_bytes = mft_len - mft_offset;
        }
        // 截断到记录大小整数倍
        run_bytes = run_bytes / rec_size as u64 * rec_size as u64;
        let mut disk_off = lcn.saturating_mul(bytes_per_cluster as u64);
        let mut remaining = run_bytes;
        while remaining > 0 {
            let take = remaining.min(chunk_bytes as u64) as usize;
            let slice = unsafe {
                std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, take)
            };
            read_exact_at(file, disk_off, slice).map_err(|e| {
                err(drive, e.raw_os_error().unwrap_or(0) as u32, "读取 $MFT 数据失败")
            })?;
            stats.bytes_read += take as u64;
            let nrec = take / rec_size;
            for r in 0..nrec {
                let rec = &mut slice[r * rec_size..(r + 1) * rec_size];
                let record_number = (mft_offset / rec_size as u64) + r as u64;
                stats.records_total += 1;
                match parse_file_record(rec, bytes_per_sector) {
                    RecordParse::BadSig => stats.bad_sig += 1,
                    RecordParse::BadFixup => stats.bad_fixup += 1,
                    RecordParse::Parsed {
                        sequence,
                        in_use,
                        base_ref_full,
                        names,
                    } => {
                        if debug && debug_recs.contains(&record_number) {
                            eprintln!(
                                "REC {} #{} seq={} in_use={} base_ref={:#x} names={:?}",
                                drive,
                                record_number,
                                sequence,
                                in_use,
                                base_ref_full,
                                names
                                    .iter()
                                    .map(|(p, a, n)| (
                                        format!("{:#x}", p),
                                        format!("{:#x}", a),
                                        String::from_utf16_lossy(n)
                                    ))
                                    .collect::<Vec<_>>()
                            );
                        }
                        if !in_use {
                            stats.not_in_use += 1;
                            continue;
                        }
                        stats.records_in_use += 1;
                        if base_ref_full != 0 {
                            // 扩展记录：其 $FILE_NAME 属于 base record 指向的文件
                            stats.extension_records += 1;
                            stats.extension_names += names.len() as u64;
                            for (parent, attrs, name) in &names {
                                on_name(base_ref_full, *parent, *attrs, name);
                                stats.names_emitted += 1;
                            }
                            continue;
                        }
                        let frn = ((sequence as u64) << 48)
                            | (record_number & 0x0000_FFFF_FFFF_FFFF);
                        for (parent, attrs, name) in &names {
                            on_name(frn, *parent, *attrs, name);
                            stats.names_emitted += 1;
                        }
                    }
                }
            }
            disk_off += take as u64;
            mft_offset += take as u64;
            remaining -= take as u64;
        }
    }
    if debug {
        eprintln!(
            "MFT {} records_total={} in_use={} not_in_use={} bad_sig={} bad_fixup={} ext_records={} ext_names={} names_emitted={} runs={} mft_len={} bytes_read={}",
            drive, stats.records_total, stats.records_in_use, stats.not_in_use,
            stats.bad_sig, stats.bad_fixup, stats.extension_records, stats.extension_names,
            stats.names_emitted, run_count, mft_len, stats.bytes_read
        );
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runlist_basic() {
        // 长度 3 簇 @ LCN 0x1234；长度 2 簇，偏移 +5（LCN 0x1239）
        let data = [0x21, 0x03, 0x34, 0x12, 0x11, 0x02, 0x05, 0x00];
        let runs = parse_runlist(&data);
        assert_eq!(runs, vec![(0x1234, 3), (0x1239, 2)]);
    }

    #[test]
    fn runlist_negative_delta() {
        // 长度 1 簇 @ 0x10；长度 4 簇，偏移 -0x08 → 0x08
        let data = [0x11, 0x01, 0x10, 0x11, 0x04, 0xF8, 0x00];
        let runs = parse_runlist(&data);
        assert_eq!(runs, vec![(0x10, 1), (0x08, 4)]);
    }
}
