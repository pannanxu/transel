//! 系统默认 UI 字体的解析。
//!
//! GPUI 的 `.SystemUIFont` 在 Linux 上会落到 GPUI 自带的固定字体栈
//! （`IBM Plex Sans` → `Noto Sans`），既不读桌面环境的字体设置，也不读
//! fontconfig 的 `sans-serif` 偏好，中文只能靠内置回退栈补字，于是界面
//! 显示的不是用户系统里配置的无衬线字体。
//!
//! 这里直接调 fontconfig 的 C API 取 `sans-serif` 的首选族，与
//! `fc-match sans-serif` 完全一致；KDE / GNOME / niri 等桌面通用，
//! 不依赖 `kreadconfig` 之类的桌面专有工具，也不需要 `fc-match` 子进程。
//!
//! fontconfig 以 dlopen 方式加载（`yeslogic-fontconfig-sys` 的 `dlopen`
//! 特性），与 gpui 在 Linux 上的做法一致：不把 libfontconfig 链进二进制，
//! 也不需要在打包机上装 fontconfig 开发包。

use std::ffi::CStr;

/// GPUI 的虚拟字体族。取不到系统字体时的兜底。
pub const SYSTEM_UI_FONT: &str = ".SystemUIFont";

/// 界面使用的字体族名。
///
/// 优先级：`TRANSEL_FONT_FAMILY` 环境变量 → fontconfig 的 `sans-serif`
/// 首选族 → [`SYSTEM_UI_FONT`]。
pub fn ui_font_family() -> String {
    if let Ok(family) = std::env::var("TRANSEL_FONT_FAMILY")
        && !family.trim().is_empty()
    {
        return family.trim().to_string();
    }
    system_ui_font().unwrap_or_else(|| SYSTEM_UI_FONT.to_string())
}

/// fontconfig 的 `sans-serif` 首选族名。
#[cfg(target_os = "linux")]
fn system_ui_font() -> Option<String> {
    use fontconfig as ffi;
    use fontconfig::statics::LIB;

    let name = std::ffi::CString::new("sans-serif").ok()?;
    // SAFETY: 以下调用都在 fontconfig 的约定内：FcNameParse 返回的 pattern
    // 由 FcPatternDestroy 释放；FcFontMatch 返回的 pattern 同样需要销毁；
    // FcPatternGetString 返回的字符串由 fontconfig 持有，读取期间有效。
    // LIB 是 dlopen 出来的函数表，调用前已由 statics 完成符号解析。
    unsafe {
        let pattern = (LIB.FcNameParse)(name.as_ptr() as *const ffi::FcChar8);
        if pattern.is_null() {
            return None;
        }
        let config = (LIB.FcConfigGetCurrent)();
        (LIB.FcConfigSubstitute)(config, pattern, ffi::FcMatchPattern);
        (LIB.FcDefaultSubstitute)(pattern);

        // FcFontMatch 要求 result 指针非空（内部有断言），用局部变量接住。
        let mut result = ffi::FcResultMatch;
        let matched = (LIB.FcFontMatch)(config, pattern, &mut result);
        (LIB.FcPatternDestroy)(pattern);
        if matched.is_null() || result != ffi::FcResultMatch {
            return None;
        }

        let mut family: *mut ffi::FcChar8 = std::ptr::null_mut();
        let ok = (LIB.FcPatternGetString)(matched, c"family".as_ptr(), 0, &mut family)
            == ffi::FcResultMatch
            && !family.is_null();
        let resolved = if ok {
            CStr::from_ptr(family as *const std::ffi::c_char)
                .to_str()
                .ok()
                .map(str::to_string)
        } else {
            None
        };
        (LIB.FcPatternDestroy)(matched);

        // fontconfig 可能返回逗号分隔的候选列表，取第一个。
        resolved.and_then(|value| {
            value
                .split(',')
                .map(str::trim)
                .find(|part| !part.is_empty())
                .map(str::to_string)
        })
    }
}

#[cfg(not(target_os = "linux"))]
fn system_ui_font() -> Option<String> {
    None
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::system_ui_font;

    #[test]
    fn resolves_a_non_empty_family() {
        // 解析不出来时功能退化为 `.SystemUIFont`，这里只断言「不会返回
        // 空白族名」和「不会返回逗号分隔的候选列表」。
        if let Some(family) = system_ui_font() {
            assert!(!family.trim().is_empty());
            assert!(!family.contains(','));
        }
    }
}
