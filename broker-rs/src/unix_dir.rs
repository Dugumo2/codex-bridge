//! Unix 跨数据根共享目录的安全形状：必须由当前用户所有、权限恰好 0700，且不是链接。

use std::os::unix::fs::MetadataExt;

/// 判断元数据是否属于当前用户私有的 0700 目录。调用方使用 `symlink_metadata`，链接因此不会通过。
pub(crate) fn user_private_directory(metadata: &std::fs::Metadata, uid: u32) -> bool {
    metadata.file_type().is_dir() && metadata.uid() == uid && metadata.mode() & 0o777 == 0o700
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn 共享目录核验覆盖属主类型与权限() {
        let unique = format!(
            "cxb-dir-check-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let uid = unsafe { libc::getuid() };
        let metadata = std::fs::symlink_metadata(&root).unwrap();
        assert!(user_private_directory(&metadata, uid));
        assert!(
            !user_private_directory(&metadata, uid + 1),
            "属主不符必须拒绝"
        );

        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let metadata = std::fs::symlink_metadata(&root).unwrap();
        assert!(!user_private_directory(&metadata, uid), "权限放宽必须拒绝");

        let file = root.join("file");
        std::fs::write(&file, b"x").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
        let metadata = std::fs::symlink_metadata(&file).unwrap();
        assert!(!user_private_directory(&metadata, uid), "普通文件必须拒绝");
        std::fs::remove_dir_all(root).unwrap();
    }
}
