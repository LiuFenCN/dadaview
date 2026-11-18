//! 缩略图 COM 服务器的 CLSID（唯一权威定义）。
//!
//! 由两处共享：
//!   * 主程序 `src/file_assoc.rs` —— 写注册表（CLSID / Approved / 各格式 ShellEx）
//!   * `thumb/` 缩略图 DLL       —— `DllGetClassObject` 里比对 CLSID
//!
//! 改这里一处即可，两边自动同步。

pub(crate) const CLSID_DATA1: u32 = 0x2B7C_4E19;
pub(crate) const CLSID_DATA2: u16 = 0x5A3D;
pub(crate) const CLSID_DATA3: u16 = 0x4F62;
pub(crate) const CLSID_DATA4: [u8; 8] = [0x9C, 0xE8, 0x31, 0x07, 0x5D, 0xB2, 0xA6, 0x04];

/// 注册表里使用的 `{2B7C4E19-5A3D-4F62-9CE8-31075DB2A604}` 形式
pub(crate) fn clsid_string() -> String {
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        CLSID_DATA1,
        CLSID_DATA2,
        CLSID_DATA3,
        CLSID_DATA4[0],
        CLSID_DATA4[1],
        CLSID_DATA4[2],
        CLSID_DATA4[3],
        CLSID_DATA4[4],
        CLSID_DATA4[5],
        CLSID_DATA4[6],
        CLSID_DATA4[7],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clsid_string_is_canonical() {
        assert_eq!(clsid_string(), "{2B7C4E19-5A3D-4F62-9CE8-31075DB2A604}");
    }
}
