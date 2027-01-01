//! 通过 FSCTL_ENUM_USN_DATA 直接枚举 NTFS 卷的 MFT 记录。
//!
//! 需要管理员权限（打开卷句柄 `\\.\X:`）。不解析原始 $MFT 数据流，只读取
//! USN 枚举接口返回的每条记录：文件引用号、父引用号、属性、文件名。

use std::ffi::c_void;
use std::fmt;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, GetDriveTypeW, GetVolumeInformationW, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED;

const FSCTL_ENUM_USN_DATA: u32 = 0x0009_00b3;
const ERROR_HANDLE_EOF: u32 = 38;

pub const ATTR_DIRECTORY: u32 = 0x10;
pub const ATTR_REPARSE_POINT: u32 = 0x400;

#[repr(C)]
struct MftEnumDataV0 {
    start_file_reference_number: u64,
    low_usn: i64,
    high_usn: i64,
}

#[derive(Debug)]
pub struct MftError {
    pub drive: char,
    pub code: u32,
    pub context: &'static str,
}

impl fmt::Display for MftError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {} 失败 (Win32 错误码 {})",
            self.drive, self.context, self.code
        )
    }
}

impl std::error::Error for MftError {}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 列出所有固定磁盘且文件系统为 NTFS 的卷盘符。
pub fn list_fixed_ntfs_volumes() -> Vec<char> {
    let mut out = Vec::new();
    for c in b'A'..=b'Z' {
        let drive = c as char;
        let root = wide(&format!("{}:\\", drive));
        let dtype = unsafe { GetDriveTypeW(root.as_ptr()) };
        if dtype != DRIVE_FIXED {
            continue;
        }
        let mut fs_buf = [0u16; 64];
        let ok = unsafe {
            GetVolumeInformationW(
                root.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs_buf.as_mut_ptr(),
                fs_buf.len() as u32,
            )
        };
        if ok == 0 {
            continue;
        }
        let len = fs_buf.iter().position(|&x| x == 0).unwrap_or(fs_buf.len());
        let fs = String::from_utf16_lossy(&fs_buf[..len]);
        if fs.eq_ignore_ascii_case("NTFS") {
            out.push(drive);
        }
    }
    out
}

pub(crate) fn open_volume(drive: char) -> Result<HANDLE, MftError> {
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
    // 某些环境只允许只读打开卷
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

/// 枚举卷上所有 MFT 记录。回调参数：文件引用号、父文件引用号、文件属性、UTF-16 文件名（不含 NUL）。
/// 返回枚举到的记录总数（含元文件）。
pub fn enum_mft_records<F>(drive: char, mut on_record: F) -> Result<u64, MftError>
where
    F: FnMut(u64, u64, u32, &[u16]),
{
    let handle = open_volume(drive)?;
    let buf_bytes: usize = 1 << 20; // 1 MiB
    let mut buf: Vec<u64> = vec![0u64; buf_bytes / 8];
    let mut input = MftEnumDataV0 {
        start_file_reference_number: 0,
        low_usn: 0,
        high_usn: i64::MAX,
    };
    let mut records: u64 = 0;

    let result = loop {
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_ENUM_USN_DATA,
                &input as *const _ as *const c_void,
                std::mem::size_of::<MftEnumDataV0>() as u32,
                buf.as_mut_ptr() as *mut c_void,
                buf_bytes as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            if code == ERROR_HANDLE_EOF {
                break Ok(records);
            }
            break Err(MftError {
                drive,
                code,
                context: "DeviceIoControl(FSCTL_ENUM_USN_DATA)",
            });
        }
        let returned = returned as usize;
        if returned < 8 {
            break Ok(records);
        }
        // SAFETY: 缓冲区已按 returned 字节初始化。
        let raw = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, returned) };
        let next_start = u64::from_le_bytes(raw[0..8].try_into().unwrap());
        let mut off = 8usize;
        while off + 4 <= raw.len() {
            let rec_len = u32::from_le_bytes(raw[off..off + 4].try_into().unwrap()) as usize;
            if rec_len < 60 || off + rec_len > raw.len() {
                break;
            }
            let rec = &raw[off..off + rec_len];
            parse_record(rec, &mut on_record);
            records += 1;
            off += rec_len;
        }
        if next_start == input.start_file_reference_number {
            break Ok(records);
        }
        input.start_file_reference_number = next_start;
    };

    unsafe { CloseHandle(handle) };
    result
}

fn parse_record<F: FnMut(u64, u64, u32, &[u16])>(rec: &[u8], f: &mut F) {
    let major = u16::from_le_bytes([rec[4], rec[5]]);
    let (frn, parent, attrs, name_len, name_off) = match major {
        2 => (
            u64::from_le_bytes(rec[8..16].try_into().unwrap()),
            u64::from_le_bytes(rec[16..24].try_into().unwrap()),
            u32::from_le_bytes(rec[52..56].try_into().unwrap()),
            u16::from_le_bytes([rec[56], rec[57]]) as usize,
            u16::from_le_bytes([rec[58], rec[59]]) as usize,
        ),
        3 => (
            u64::from_le_bytes(rec[8..16].try_into().unwrap()),
            u64::from_le_bytes(rec[24..32].try_into().unwrap()),
            u32::from_le_bytes(rec[68..72].try_into().unwrap()),
            u16::from_le_bytes([rec[72], rec[73]]) as usize,
            u16::from_le_bytes([rec[74], rec[75]]) as usize,
        ),
        _ => return,
    };
    if name_off + name_len > rec.len() || name_len % 2 != 0 {
        return;
    }
    let bytes = &rec[name_off..name_off + name_len];
    // Windows x64 为小端，UTF-16 码元可直接零拷贝为 &[u16]（name_off 为偶数偏移）。
    // SAFETY: 对齐由 USN 记录格式保证（FileNameOffset 为 2 的倍数），长度已校验。
    let name: &[u16] =
        unsafe { std::slice::from_raw_parts(bytes.as_ptr() as *const u16, name_len / 2) };
    f(frn, parent, attrs, name);
}
