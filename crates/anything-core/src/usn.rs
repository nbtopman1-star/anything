//! USN 变更日志读取：查询日志状态、按游标读取变更记录。

use std::ffi::c_void;
use std::fs::File;
use std::os::windows::io::{AsRawHandle, FromRawHandle};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
use windows_sys::Win32::System::IO::DeviceIoControl;

use crate::mft::{self, MftError};

const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00f4;
const FSCTL_READ_USN_JOURNAL: u32 = 0x0009_00bb;

const ERROR_HANDLE_EOF: u32 = 38;
const ERROR_INVALID_FUNCTION: u32 = 1;
const ERROR_JOURNAL_DELETE_IN_PROGRESS: u32 = 1178;
const ERROR_JOURNAL_NOT_ACTIVE: u32 = 1179;
const ERROR_JOURNAL_ENTRY_DELETED: u32 = 1181;

pub const REASON_FILE_CREATE: u32 = 0x0000_0100;
pub const REASON_FILE_DELETE: u32 = 0x0000_0200;
pub const REASON_RENAME_OLD_NAME: u32 = 0x0000_1000;
pub const REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;
pub const REASON_HARD_LINK_CHANGE: u32 = 0x0001_0000;
pub const REASON_CLOSE: u32 = 0x8000_0000;

/// USN 日志当前状态。
#[derive(Clone, Copy, Debug)]
pub struct UsnJournal {
    pub id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    pub lowest_valid_usn: i64,
}

#[repr(C)]
#[derive(Default)]
struct UsnJournalDataV0 {
    usn_journal_id: u64,
    first_usn: i64,
    next_usn: i64,
    lowest_valid_usn: i64,
    max_usn: i64,
    maximum_size: i64,
    allocation_delta: i64,
    min_supported_major_version: u16,
    max_supported_major_version: u16,
}

#[repr(C)]
struct ReadUsnJournalDataV0 {
    start_usn: i64,
    reason_mask: u32,
    return_only_on_close: u32,
    timeout: u64,
    bytes_to_wait_for: u64,
    usn_journal_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsnReadError {
    /// 日志已回绕或游标之后的条目已被删除，需要整卷重扫
    Wrapped(u32),
    /// 日志不存在或正在删除
    NoJournal(u32),
    /// 其他 IO / 权限错误
    Io(u32),
}

impl UsnReadError {
    pub fn code(&self) -> u32 {
        match self {
            UsnReadError::Wrapped(c) | UsnReadError::NoJournal(c) | UsnReadError::Io(c) => *c,
        }
    }
}

/// 查询卷的 USN 日志状态。日志未启用时返回 `Ok(None)`。
pub fn query_journal(drive: char) -> Result<Option<UsnJournal>, MftError> {
    let handle = mft::open_volume(drive)?;
    let mut data = UsnJournalDataV0::default();
    let mut returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_QUERY_USN_JOURNAL,
            std::ptr::null(),
            0,
            &mut data as *mut _ as *mut c_void,
            std::mem::size_of::<UsnJournalDataV0>() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    let code = if ok == 0 {
        unsafe { GetLastError() }
    } else {
        0
    };
    unsafe { CloseHandle(handle) };
    if ok == 0 {
        if code == ERROR_JOURNAL_NOT_ACTIVE
            || code == ERROR_JOURNAL_DELETE_IN_PROGRESS
            || code == ERROR_INVALID_FUNCTION
        {
            return Ok(None);
        }
        return Err(MftError {
            drive,
            code,
            context: "DeviceIoControl(FSCTL_QUERY_USN_JOURNAL)",
        });
    }
    if (returned as usize) < 56 {
        return Err(MftError {
            drive,
            code: 0,
            context: "USN_JOURNAL_DATA 返回长度不足",
        });
    }
    Ok(Some(UsnJournal {
        id: data.usn_journal_id,
        first_usn: data.first_usn,
        next_usn: data.next_usn,
        lowest_valid_usn: data.lowest_valid_usn,
    }))
}

/// 从 `start_usn` 开始读取日志记录（非阻塞，读到当前末尾为止）。
/// 回调参数：(FRN, 父 FRN, 文件属性, 原因, 文件名 UTF-16)。文件名切片仅在回调期间有效。
/// 返回新的游标（下一条记录的位置）。
pub fn read_usn_records<F>(
    drive: char,
    journal_id: u64,
    start_usn: i64,
    mut on_record: F,
) -> Result<i64, UsnReadError>
where
    F: FnMut(u64, u64, u32, u32, &[u16]),
{
    let handle = mft::open_volume(drive).map_err(|e| UsnReadError::Io(e.code))?;
    // 由 File 接管句柄所有权，出错时也会自动关闭
    let file = unsafe { File::from_raw_handle(handle as std::os::windows::io::RawHandle) };
    let handle = file.as_raw_handle() as HANDLE;

    let buf_bytes: usize = 1 << 20;
    let mut buf: Vec<u64> = vec![0u64; buf_bytes / 8];
    let mut input = ReadUsnJournalDataV0 {
        start_usn,
        reason_mask: u32::MAX,
        return_only_on_close: 0,
        timeout: 0,
        bytes_to_wait_for: 0,
        usn_journal_id: journal_id,
    };
    let mut cursor = start_usn;

    loop {
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_READ_USN_JOURNAL,
                &input as *const _ as *const c_void,
                std::mem::size_of::<ReadUsnJournalDataV0>() as u32,
                buf.as_mut_ptr() as *mut c_void,
                buf_bytes as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            if code == ERROR_HANDLE_EOF {
                return Ok(cursor);
            }
            return Err(if code == ERROR_JOURNAL_ENTRY_DELETED {
                UsnReadError::Wrapped(code)
            } else if code == ERROR_JOURNAL_NOT_ACTIVE
                || code == ERROR_JOURNAL_DELETE_IN_PROGRESS
            {
                UsnReadError::NoJournal(code)
            } else {
                UsnReadError::Io(code)
            });
        }
        let returned = returned as usize;
        if returned < 8 {
            return Ok(cursor);
        }
        // SAFETY: 缓冲区已按 returned 字节由内核填充。
        let raw = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, returned) };
        let next_usn = i64::from_le_bytes(raw[0..8].try_into().unwrap());
        let mut off = 8usize;
        while off + 4 <= raw.len() {
            let rec_len = u32::from_le_bytes(raw[off..off + 4].try_into().unwrap()) as usize;
            if rec_len < 60 || off + rec_len > raw.len() {
                break;
            }
            parse_usn_record(&raw[off..off + rec_len], &mut on_record);
            off += rec_len;
        }
        if next_usn <= cursor {
            return Ok(cursor.max(next_usn));
        }
        cursor = next_usn;
        input.start_usn = cursor;
    }
}

fn parse_usn_record<F: FnMut(u64, u64, u32, u32, &[u16])>(rec: &[u8], f: &mut F) {
    let major = u16::from_le_bytes([rec[4], rec[5]]);
    let (frn, parent, reason, attrs, name_len, name_off) = match major {
        2 => (
            u64::from_le_bytes(rec[8..16].try_into().unwrap()),
            u64::from_le_bytes(rec[16..24].try_into().unwrap()),
            u32::from_le_bytes(rec[40..44].try_into().unwrap()),
            u32::from_le_bytes(rec[52..56].try_into().unwrap()),
            u16::from_le_bytes([rec[56], rec[57]]) as usize,
            u16::from_le_bytes([rec[58], rec[59]]) as usize,
        ),
        3 => (
            u64::from_le_bytes(rec[8..16].try_into().unwrap()),
            u64::from_le_bytes(rec[24..32].try_into().unwrap()),
            u32::from_le_bytes(rec[56..60].try_into().unwrap()),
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
    // SAFETY: Windows x64 小端，name_off 为 2 的倍数，长度已校验。
    let name: &[u16] =
        unsafe { std::slice::from_raw_parts(bytes.as_ptr() as *const u16, name_len / 2) };
    f(frn, parent, attrs, reason, name);
}
