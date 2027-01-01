//! 文件图标：按类型（扩展名 / 文件夹 / 无扩展名）向 Windows Shell 取系统图标，
//! 转成 RGBA 并缓存为 egui 纹理。仅可见行首次出现时加载；失败则记住并不再重试。

use std::collections::HashMap;

use eframe::egui;

/// 取图标时的边长（像素）：按 32×32 取，高分屏上缩到 16 逻辑像素仍清晰。
const ICON_PX: usize = 32;
/// 绘制边长（逻辑像素）。
const DRAW_PX: f32 = 16.0;

/// 图标缓存键：同一类型的文件共用一个图标。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum IconKey {
    Dir,
    NoExt,
    Ext(String),
}

impl IconKey {
    /// 由条目名与是否目录推导缓存键。扩展名取法同 `Path::extension`：
    /// `.gitignore` 视为无扩展名，`a.tar.gz` 取 `gz`，统一小写。
    pub fn for_entry(name: &str, is_dir: bool) -> IconKey {
        if is_dir {
            return IconKey::Dir;
        }
        match std::path::Path::new(name).extension().and_then(|e| e.to_str()) {
            Some(ext) if !ext.is_empty() => IconKey::Ext(ext.to_lowercase()),
            _ => IconKey::NoExt,
        }
    }

    fn label(&self) -> String {
        match self {
            IconKey::Dir => "dir".to_string(),
            IconKey::NoExt => "noext".to_string(),
            IconKey::Ext(e) => format!("ext:{e}"),
        }
    }
}

/// 已加载的图标纹理；`None` 表示该类型取图标失败（不再重试）。
#[derive(Default)]
pub struct IconCache {
    entries: HashMap<IconKey, Option<egui::TextureHandle>>,
}

impl IconCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn texture(&mut self, ctx: &egui::Context, key: &IconKey) -> Option<&egui::TextureHandle> {
        if !self.entries.contains_key(key) {
            let tex = load_texture(ctx, key);
            self.entries.insert(key.clone(), tex);
        }
        self.entries.get(key).and_then(|t| t.as_ref())
    }
}

/// 在 `ui` 中绘制 16×16 文件图标；取不到图标时不占位。
pub fn draw(ui: &mut egui::Ui, cache: &mut IconCache, key: &IconKey) {
    let ctx = ui.ctx().clone();
    if let Some(tex) = cache.texture(&ctx, key) {
        let sized = egui::load::SizedTexture::new(tex.id(), egui::vec2(DRAW_PX, DRAW_PX));
        ui.add(egui::Image::from_texture(sized));
    }
}

fn load_texture(ctx: &egui::Context, key: &IconKey) -> Option<egui::TextureHandle> {
    let rgba = shell_icon_rgba(key)?;
    if rgba.len() != ICON_PX * ICON_PX * 4 {
        return None;
    }
    let image = egui::ColorImage::from_rgba_unmultiplied([ICON_PX, ICON_PX], &rgba);
    Some(ctx.load_texture(
        format!("file-icon-{}", key.label()),
        image,
        egui::TextureOptions::LINEAR,
    ))
}

fn ensure_com() {
    use std::sync::Once;
    use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        // 返回值忽略：已初始化或已以其他套间模型初始化都不影响 Shell 图标查询。
        let _ = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
    });
}

/// 按类型向 Shell 取 32×32 图标，返回 RGBA（每像素 4 字节，行优先）。
fn shell_icon_rgba(key: &IconKey) -> Option<Vec<u8>> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    };
    use windows_sys::Win32::UI::Shell::{
        SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_USEFILEATTRIBUTES,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::DestroyIcon;

    ensure_com();

    // SHGFI_USEFILEATTRIBUTES：只看传入的属性与文件名，不访问磁盘。
    let (probe, attrs) = match key {
        IconKey::Dir => ("x".to_string(), FILE_ATTRIBUTE_DIRECTORY),
        IconKey::NoExt => ("x".to_string(), FILE_ATTRIBUTE_NORMAL),
        IconKey::Ext(ext) => (format!("x.{ext}"), FILE_ATTRIBUTE_NORMAL),
    };
    let wide: Vec<u16> = probe.encode_utf16().chain(std::iter::once(0)).collect();
    let mut info: SHFILEINFOW = unsafe { std::mem::zeroed() };
    let flags = SHGFI_ICON | SHGFI_LARGEICON | SHGFI_USEFILEATTRIBUTES;
    let ok = unsafe {
        SHGetFileInfoW(
            wide.as_ptr(),
            attrs,
            &mut info,
            std::mem::size_of::<SHFILEINFOW>() as u32,
            flags,
        )
    };
    if ok == 0 || info.hIcon.is_null() {
        return None;
    }
    let rgba = unsafe { hicon_to_rgba(info.hIcon) };
    unsafe { DestroyIcon(info.hIcon) };
    rgba
}

/// 把 HICON 转成 RGBA 像素（32×32，行优先）。
unsafe fn hicon_to_rgba(hicon: windows_sys::Win32::UI::WindowsAndMessaging::HICON) -> Option<Vec<u8>> {
    use windows_sys::Win32::Graphics::Gdi::{CreateCompatibleDC, DeleteDC, DeleteObject, HDC};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetIconInfo, ICONINFO};

    let mut ii: ICONINFO = std::mem::zeroed();
    if GetIconInfo(hicon, &mut ii) == 0 {
        return None;
    }

    let result = (|| {
        if ii.hbmColor.is_null() {
            return None;
        }
        let hdc: HDC = CreateCompatibleDC(std::ptr::null_mut());
        if hdc.is_null() {
            return None;
        }
        let out = dib_bgra(hdc, ii.hbmColor).and_then(|mut color| {
            let has_alpha = color.chunks_exact(4).any(|p| p[3] != 0);
            if !has_alpha {
                // 老式图标颜色位图不带 alpha，用 AND 掩码还原透明度（掩码位 1 = 透明）。
                if ii.hbmMask.is_null() {
                    return None;
                }
                let mask = dib_bgra(hdc, ii.hbmMask)?;
                for (p, m) in color.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
                    p[3] = if m[0] == 0 { 255 } else { 0 };
                }
            }
            // BGRA -> RGBA
            for p in color.chunks_exact_mut(4) {
                p.swap(0, 2);
            }
            Some(color)
        });
        DeleteDC(hdc);
        out
    })();

    if !ii.hbmColor.is_null() {
        DeleteObject(ii.hbmColor);
    }
    if !ii.hbmMask.is_null() {
        DeleteObject(ii.hbmMask);
    }
    result
}

/// 用 GetDIBits 把位图读成 32bpp 自顶向下的 BGRA 缓冲。
unsafe fn dib_bgra(hdc: windows_sys::Win32::Graphics::Gdi::HDC, hbm: windows_sys::Win32::Graphics::Gdi::HBITMAP) -> Option<Vec<u8>> {
    use windows_sys::Win32::Graphics::Gdi::{
        GetDIBits, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };
    let mut bmi: BITMAPINFO = std::mem::zeroed();
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: ICON_PX as i32,
        biHeight: -(ICON_PX as i32), // 负高度 = 自顶向下
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        biSizeImage: 0,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };
    let mut buf = vec![0u8; ICON_PX * ICON_PX * 4];
    let lines = GetDIBits(
        hdc,
        hbm,
        0,
        ICON_PX as u32,
        buf.as_mut_ptr() as *mut core::ffi::c_void,
        &mut bmi,
        DIB_RGB_COLORS,
    );
    if lines == 0 {
        None
    } else {
        Some(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_key_by_type() {
        assert_eq!(IconKey::for_entry("readme.txt", false), IconKey::Ext("txt".into()));
        assert_eq!(IconKey::for_entry("README.TXT", false), IconKey::Ext("txt".into()));
        assert_eq!(IconKey::for_entry("archive.tar.gz", false), IconKey::Ext("gz".into()));
        assert_eq!(IconKey::for_entry("报告.DOCX", false), IconKey::Ext("docx".into()));
        // 无扩展名：前导点的隐藏文件、普通无后缀文件、仅尾部有点
        assert_eq!(IconKey::for_entry(".gitignore", false), IconKey::NoExt);
        assert_eq!(IconKey::for_entry("Makefile", false), IconKey::NoExt);
        assert_eq!(IconKey::for_entry("foo.", false), IconKey::NoExt);
        assert_eq!(IconKey::for_entry("", false), IconKey::NoExt);
        // 目录始终是文件夹图标，名字里带点也不按扩展名算
        assert_eq!(IconKey::for_entry("folder", true), IconKey::Dir);
        assert_eq!(IconKey::for_entry("v1.2", true), IconKey::Dir);
    }

    #[test]
    fn shell_icon_returns_rgba() {
        let rgba = shell_icon_rgba(&IconKey::Ext("txt".into())).expect("取 txt 图标失败");
        assert_eq!(rgba.len(), ICON_PX * ICON_PX * 4);
        // 至少有一部分像素不透明
        assert!(rgba.chunks_exact(4).any(|p| p[3] != 0));
        let dir = shell_icon_rgba(&IconKey::Dir).expect("取文件夹图标失败");
        assert_eq!(dir.len(), ICON_PX * ICON_PX * 4);
    }
}
