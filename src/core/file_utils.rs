use tokio::fs::File;
use std::fs::File as SyncFile;

/// 单个下载文件的安全上限（1 PiB）：不再人为限制 4GB，仅防御溢出与异常超大声明
pub const MAX_FILE_SIZE: i64 = 1_i64 << 50;
/// 保存路径的最大长度，避免超长路径造成日志/系统调用异常
const MAX_SAVE_PATH_LEN: usize = 4096;

/// 校验目标文件大小：拒绝负数与超出上限的值。
pub fn validate_file_size(size: i64) -> Result<(), String> {
    if size < 0 {
        return Err(format!("Invalid file size: {} (must be >= 0)", size));
    }
    if size > MAX_FILE_SIZE {
        return Err(format!(
            "File size {} exceeds maximum supported size ({} bytes)",
            size, MAX_FILE_SIZE
        ));
    }
    Ok(())
}

/// 校验保存路径：拒绝空路径、NUL 与超长路径。
pub fn validate_save_path(save_path: &str) -> Result<(), String> {
    if save_path.trim().is_empty() {
        return Err("Invalid save path: empty path".to_string());
    }
    if save_path.len() > MAX_SAVE_PATH_LEN {
        return Err(format!("Invalid save path: path too long ({} bytes)", save_path.len()));
    }
    if save_path.chars().any(|c| c == '\0' || c.is_control()) {
        return Err("Invalid save path: contains control characters".to_string());
    }
    Ok(())
}

fn validate_inputs(save_path: &str, file_size: Option<i64>) -> Result<(), String> {
    validate_save_path(save_path)?;
    if let Some(size) = file_size {
        validate_file_size(size)?;
    }
    Ok(())
}

pub async fn create_download_file(
    save_path: &str,
    file_size: Option<i64>,
) -> Result<File, Box<dyn std::error::Error + Send + Sync>> {
    // 先校验再创建，避免在参数非法时截断/创建目标文件
    validate_inputs(save_path, file_size)?;

    let file = File::create(save_path).await
        .map_err(|e| format!("Failed to create file: {}", e))?;

    Ok(file)
}

pub fn create_download_file_sync(
    save_path: &str,
    file_size: Option<i64>,
) -> Result<SyncFile, String> {
    validate_inputs(save_path, file_size)?;

    let file = SyncFile::create(save_path)
        .map_err(|e| format!("Failed to create file: {}", e))?;

    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_file_size_rejects_negative_and_oversize() {
        assert!(validate_file_size(-1).is_err());
        assert!(validate_file_size(MAX_FILE_SIZE + 1).is_err());
        assert!(validate_file_size(0).is_ok());
        assert!(validate_file_size(MAX_FILE_SIZE).is_ok());
    }

    #[test]
    fn test_validate_file_size_allows_large_files_over_4gb() {
        // 不再受旧 FAT32 4GB 上限限制
        assert!(validate_file_size(5 * 1024 * 1024 * 1024).is_ok());
        assert!(validate_file_size(100 * 1024 * 1024 * 1024).is_ok());
    }

    #[test]
    fn test_validate_save_path_rejects_empty_and_control() {
        assert!(validate_save_path("").is_err());
        assert!(validate_save_path("   ").is_err());
        assert!(validate_save_path("/tmp/a\0b").is_err());
        assert!(validate_save_path("/tmp/a\nb").is_err());
        assert!(validate_save_path("a".repeat(MAX_SAVE_PATH_LEN + 1).as_str()).is_err());
        assert!(validate_save_path("/tmp/ok.bin").is_ok());
    }

    #[tokio::test]
    async fn test_invalid_size_does_not_create_file() {
        let dir = std::env::temp_dir().join(format!("tld_file_utils_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("invalid_size.bin");
        let path_str = path.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&path);

        assert!(create_download_file(&path_str, Some(-1)).await.is_err());
        assert!(create_download_file(&path_str, Some(MAX_FILE_SIZE + 1)).await.is_err());
        assert!(!path.exists(), "非法大小不应创建目标文件");

        assert!(create_download_file_sync(&path_str, Some(MAX_FILE_SIZE + 1)).is_err());
        assert!(!path.exists(), "同步创建在非法大小时不应创建目标文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_invalid_path_does_not_create_file() {
        let bad = "/tmp/tld_bad\npath.bin";
        assert!(create_download_file_sync(bad, Some(1)).is_err());
    }
}
