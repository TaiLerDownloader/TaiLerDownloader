use tokio::fs::File;
use std::fs::File as SyncFile;
use std::path::{Path, PathBuf};

/// 单个下载文件的安全上限（1 PiB）：不再人为限制 4GB，仅防御溢出与异常超大声明
pub const MAX_FILE_SIZE: i64 = 1_i64 << 50;
/// 保存路径的最大长度，避免超长路径造成日志/系统调用异常
const MAX_SAVE_PATH_LEN: usize = 4096;

/// 目标文件已存在时的覆盖策略。
/// 默认 `Overwrite` 与历史行为一致（下载完成后原子替换旧文件）；
/// `FailIfExists` 在目标文件（含符号链接）已存在时拒绝下载，避免静默覆盖用户数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverwritePolicy {
    #[default]
    Overwrite,
    FailIfExists,
}

impl OverwritePolicy {
    pub fn from_code(code: i32) -> Result<Self, String> {
        match code {
            0 => Ok(OverwritePolicy::Overwrite),
            1 => Ok(OverwritePolicy::FailIfExists),
            _ => Err(format!("invalid overwrite policy code: {} (expected 0 or 1)", code)),
        }
    }
}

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

/// 拒绝通过符号链接（以及目录）写入目标，防 symlink 攻击与意外覆盖。
pub fn reject_unsafe_target(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!("Refusing to write through symlink: {}", path.display()));
            }
            if meta.file_type().is_dir() {
                return Err(format!("Invalid save path: target is a directory: {}", path.display()));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Failed to inspect save path {}: {}", path.display(), e)),
    }
}

/// 在写入前检查目标状态与覆盖策略（不创建文件）。
pub fn check_target_for_write(save_path: &str, policy: OverwritePolicy) -> Result<(), String> {
    validate_save_path(save_path)?;
    let path = Path::new(save_path);
    reject_unsafe_target(path)?;
    match policy {
        OverwritePolicy::Overwrite => Ok(()),
        OverwritePolicy::FailIfExists => match std::fs::symlink_metadata(path) {
            Ok(_) => Err(format!("Target file already exists: {}", save_path)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("Failed to inspect save path {}: {}", save_path, e)),
        },
    }
}

/// 逐级创建缺失的父目录（新建目录在 Unix 上权限为 0700），不修改已存在目录权限。
fn ensure_parent_dir_secure(path: &Path) -> Result<(), String> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    if parent.exists() {
        if !parent.is_dir() {
            return Err(format!("Invalid save path: parent is not a directory: {}", parent.display()));
        }
        return Ok(());
    }
    let mut missing = Vec::new();
    let mut cur = parent.to_path_buf();
    loop {
        if cur.exists() {
            break;
        }
        missing.push(cur.clone());
        match cur.parent() {
            Some(p) if !p.as_os_str().is_empty() => cur = p.to_path_buf(),
            _ => break,
        }
    }
    for dir in missing.into_iter().rev() {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("Failed to create directory {}: {}", dir.display(), e)),
        }
    }
    Ok(())
}

/// 安全打开文件：
/// - 拒绝符号链接目标（Unix 使用 O_NOFOLLOW，Windows 使用 FILE_FLAG_OPEN_REPARSE_POINT + 预检查）；
/// - 新建/打开后收紧权限为 0600（Unix）；
/// - 设置 O_CLOEXEC，避免句柄泄漏给子进程。
fn open_sync_secure(
    path: &Path,
    create: bool,
    truncate: bool,
    write: bool,
) -> Result<SyncFile, String> {
    reject_unsafe_target(path)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(!write).write(write);
    if create {
        opts.create(true);
    }
    if truncate {
        opts.truncate(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        opts.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let open_result = opts.open(path).map_err(|e| format!("Failed to open file {}: {}", path.display(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = open_result.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    Ok(open_result)
}

/// 以安全方式创建/截断下载文件（0600，拒绝 symlink）。
pub async fn create_download_file(
    save_path: &str,
    file_size: Option<i64>,
) -> Result<File, Box<dyn std::error::Error + Send + Sync>> {
    // 先校验再创建，避免在参数非法时截断/创建目标文件
    validate_inputs(save_path, file_size)?;
    let path = Path::new(save_path);
    ensure_parent_dir_secure(path)?;
    let file = open_sync_secure(path, true, true, true)
        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
    Ok(File::from_std(file))
}

pub fn create_download_file_sync(
    save_path: &str,
    file_size: Option<i64>,
) -> Result<SyncFile, String> {
    validate_inputs(save_path, file_size)?;
    let path = Path::new(save_path);
    ensure_parent_dir_secure(path)?;
    open_sync_secure(path, true, true, true)
}

/// 以安全方式打开已存在的下载文件用于随机写入/断点续传（不截断，拒绝 symlink）。
pub async fn open_download_file_rw(
    save_path: &str,
) -> Result<File, Box<dyn std::error::Error + Send + Sync>> {
    validate_save_path(save_path)?;
    let path = Path::new(save_path);
    let file = open_sync_secure(path, false, false, true)
        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
    Ok(File::from_std(file))
}

/// 生成不可预测的随机令牌（结合操作系统随机种子的 RandomState、时间、PID 与递增计数）
fn random_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let pid = std::process::id() as u64;
    let mut out = String::with_capacity(32);
    for round in 0..2u64 {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u64(pid);
        hasher.write_u64(nanos);
        hasher.write_u64(counter);
        hasher.write_u64(round);
        out.push_str(&format!("{:016x}", hasher.finish()));
    }
    out
}

/// 生成随机 staging 临时文件候选路径（同目录隐藏文件，保证同文件系统 rename 原子性）。
/// 注意：路径仅作候选，实际创建必须使用 O_EXCL（create_new）防碰撞/抢占。
pub fn staging_path(save_path: &str) -> Result<PathBuf, String> {
    validate_save_path(save_path)?;
    let path = Path::new(save_path);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("Invalid save path: missing file name: {}", save_path))?;
    if file_name == "." || file_name == ".." {
        return Err(format!("Invalid save path: illegal file name: {}", save_path));
    }
    let temp_name = format!(".{}.{}.tldpart", file_name, random_token());
    let temp_path = path.with_file_name(temp_name);
    if temp_path.to_string_lossy().len() > MAX_SAVE_PATH_LEN {
        return Err("Invalid save path: staging path too long".to_string());
    }
    Ok(temp_path)
}

/// 以 O_EXCL（create_new）方式创建权限 0600 的 staging 文件；文件已存在则返回 AlreadyExists。
fn open_exclusive_staging(path: &Path) -> Result<SyncFile, std::io::Error> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        opts.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

fn create_staging_file_sync_inner(
    save_path: &str,
    file_size: Option<i64>,
) -> Result<(SyncFile, PathBuf), String> {
    validate_inputs(save_path, file_size)?;
    let final_path = Path::new(save_path);
    reject_unsafe_target(final_path)?;
    ensure_parent_dir_secure(final_path)?;
    // 随机路径 + O_EXCL，最多重试 16 次极小概率碰撞
    for _ in 0..16 {
        let temp_path = staging_path(save_path)?;
        match open_exclusive_staging(&temp_path) {
            Ok(file) => return Ok((file, temp_path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "Failed to create staging file {}: {}",
                    temp_path.display(),
                    e
                ))
            }
        }
    }
    Err("Failed to allocate unique staging file after retries".to_string())
}

/// 原子提交临时文件到最终路径（同目录 rename），并确保数据落盘。
pub fn commit_staging_file_sync(
    temp_path: &Path,
    save_path: &str,
    policy: OverwritePolicy,
) -> Result<(), String> {
    validate_save_path(save_path)?;
    let final_path = Path::new(save_path);
    // 同步临时文件数据到磁盘
    let file = open_sync_secure(temp_path, false, false, true)?;
    file.sync_all().map_err(|e| format!("Failed to sync staging file: {}", e))?;
    drop(file);

    match policy {
        OverwritePolicy::Overwrite => {
            // Unix rename 原子替换；Windows rename 使用 MoveFileEx 替换已存在文件
            std::fs::rename(temp_path, final_path)
                .map_err(|e| format!("Failed to commit download file {}: {}", final_path.display(), e))
        }
        OverwritePolicy::FailIfExists => {
            if std::fs::symlink_metadata(final_path).is_ok() {
                return Err(format!("Target file already exists: {}", save_path));
            }
            // hard_link 在同文件系统上是原子且不覆盖已有目标的“创建提交”
            std::fs::hard_link(temp_path, final_path)
                .map_err(|e| format!("Failed to commit download file {}: {}", final_path.display(), e))?;
            let _ = std::fs::remove_file(temp_path);
            Ok(())
        }
    }
}

/// 异步临时文件句柄：写入同目录随机临时文件（O_EXCL 创建），成功提交时原子 rename；
/// 未提交且未 persist 时 drop 自动删除临时文件。
pub struct StagedFile {
    file: Option<File>,
    temp_path: PathBuf,
    final_path: String,
    committed: bool,
}

impl StagedFile {
    pub async fn create(
        save_path: &str,
        file_size: Option<i64>,
        policy: OverwritePolicy,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        check_target_for_write(save_path, policy)?;
        let (std_file, temp_path) = create_staging_file_sync_inner(save_path, file_size)
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
        Ok(StagedFile {
            file: Some(File::from_std(std_file)),
            temp_path,
            final_path: save_path.to_string(),
            committed: false,
        })
    }

    /// 接管已存在（暂停/失败残留）的 staging 临时文件，用于断点续传/重试
    pub fn from_existing(temp_path: PathBuf, save_path: &str) -> Result<Self, String> {
        validate_save_path(save_path)?;
        let meta = std::fs::symlink_metadata(&temp_path)
            .map_err(|e| format!("Staging file missing: {}", e))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("Invalid staging file type".to_string());
        }
        Ok(StagedFile {
            file: None,
            temp_path,
            final_path: save_path.to_string(),
            committed: false,
        })
    }

    pub fn file_mut(&mut self) -> &mut File {
        self.file.as_mut().expect("staged file already committed")
    }

    pub fn temp_path(&self) -> &Path {
        &self.temp_path
    }

    /// 将临时文件已写入的数据 flush 并同步落盘；无持有句柄（续传接管）时重新打开句柄同步
    async fn sync_data(&mut self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if let Some(mut file) = self.file.take() {
            use tokio::io::AsyncWriteExt;
            file.flush().await.map_err(|e| format!("Failed to flush file: {}", e))?;
            file.sync_all().await.map_err(|e| format!("Failed to sync file: {}", e))?;
        } else if self.temp_path.exists() {
            let file = tokio::fs::OpenOptions::new()
                .write(true)
                .open(&self.temp_path)
                .await
                .map_err(|e| format!("Failed to open staging file for sync: {}", e))?;
            file.sync_all().await.map_err(|e| format!("Failed to sync file: {}", e))?;
        }
        Ok(())
    }

    /// 保留临时文件（用于暂停/失败后的断点续传），返回前确保数据已落盘
    pub async fn persist(mut self) -> Result<PathBuf, Box<dyn std::error::Error + Send + Sync>> {
        self.sync_data().await?;
        self.committed = true;
        Ok(self.temp_path.clone())
    }

    pub async fn commit(mut self, policy: OverwritePolicy) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.sync_data().await?;
        commit_staging_file_sync(&self.temp_path, &self.final_path, policy)
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.temp_path);
        }
    }
}

/// 同步版本临时文件句柄（供阻塞线程内的 FTP 下载使用）。
pub struct StagedSyncFile {
    file: Option<SyncFile>,
    temp_path: PathBuf,
    final_path: String,
    committed: bool,
}

impl StagedSyncFile {
    pub fn create(
        save_path: &str,
        file_size: Option<i64>,
        policy: OverwritePolicy,
    ) -> Result<Self, String> {
        check_target_for_write(save_path, policy)?;
        let (file, temp_path) = create_staging_file_sync_inner(save_path, file_size)?;
        Ok(StagedSyncFile {
            file: Some(file),
            temp_path,
            final_path: save_path.to_string(),
            committed: false,
        })
    }

    pub fn file_mut(&mut self) -> &mut SyncFile {
        self.file.as_mut().expect("staged file already committed")
    }

    pub fn temp_path(&self) -> &Path {
        &self.temp_path
    }

    pub fn commit(mut self, policy: OverwritePolicy) -> Result<(), String> {
        if let Some(file) = self.file.take() {
            let _ = file.sync_all();
        }
        commit_staging_file_sync(&self.temp_path, &self.final_path, policy)?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for StagedSyncFile {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.temp_path);
        }
    }
}

impl std::io::Write for StagedSyncFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.file.as_mut().expect("staged file already committed").write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.as_mut().expect("staged file already committed").flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tld_file_utils_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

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

    #[test]
    fn test_overwrite_policy_from_code() {
        assert_eq!(OverwritePolicy::from_code(0).unwrap(), OverwritePolicy::Overwrite);
        assert_eq!(OverwritePolicy::from_code(1).unwrap(), OverwritePolicy::FailIfExists);
        assert!(OverwritePolicy::from_code(2).is_err());
        assert!(OverwritePolicy::from_code(-1).is_err());
    }

    #[tokio::test]
    async fn test_invalid_size_does_not_create_file() {
        let dir = unique_temp_dir("invalid_size");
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

    #[cfg(unix)]
    #[tokio::test]
    async fn test_symlink_target_rejected_and_not_followed() {
        use std::os::unix::fs::symlink;

        let dir = unique_temp_dir("symlink");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"original-secret").unwrap();
        let link = dir.join("link.bin");
        symlink(&victim, &link).unwrap();
        let link_str = link.to_string_lossy().to_string();

        assert!(create_download_file(&link_str, Some(8)).await.is_err(), "不应跟随符号链接创建文件");
        assert!(create_download_file_sync(&link_str, Some(8)).is_err());
        assert!(open_download_file_rw(&link_str).await.is_err());
        assert!(check_target_for_write(&link_str, OverwritePolicy::Overwrite).is_err());
        assert!(StagedFile::create(&link_str, Some(8), OverwritePolicy::Overwrite).await.is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"original-secret");
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_staging_commit_is_atomic_and_permissions_are_0600() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::AsyncWriteExt;

        let dir = unique_temp_dir("staging");
        let nested = dir.join("private_dir");
        let target = nested.join("file.bin");
        let target_str = target.to_string_lossy().to_string();

        // 首次下载：写入临时文件后原子提交，目录 0700、文件 0600
        let mut staged = StagedFile::create(&target_str, Some(5), OverwritePolicy::Overwrite).await.unwrap();
        staged.file_mut().write_all(b"hello").await.unwrap();
        // 提交前目标文件不存在，仅有同目录随机临时文件（O_EXCL 创建）
        assert!(!target.exists());
        let staged_temp = staged.temp_path().to_path_buf();
        assert!(staged_temp.exists());
        assert!(staged_temp.file_name().unwrap().to_string_lossy().ends_with(".tldpart"));
        staged.commit(OverwritePolicy::Overwrite).await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"hello");
        assert!(!staged_temp.exists());
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "下载文件权限应为 0600，实际 {:o}", mode);
        let dir_mode = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "新建目录权限应为 0700，实际 {:o}", dir_mode);

        // 覆盖策略：Overwrite 原子替换
        let mut staged2 = StagedFile::create(&target_str, Some(3), OverwritePolicy::Overwrite).await.unwrap();
        staged2.file_mut().write_all(b"new").await.unwrap();
        staged2.commit(OverwritePolicy::Overwrite).await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");

        // FailIfExists：目标已存在时拒绝，且原文件不变
        assert!(check_target_for_write(&target_str, OverwritePolicy::FailIfExists).is_err());
        assert!(StagedFile::create(&target_str, Some(3), OverwritePolicy::FailIfExists).await.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"new");

        // 未提交的临时文件在 drop 时清理
        let other = dir.join("partial.bin");
        let other_str = other.to_string_lossy().to_string();
        let other_temp;
        {
            let mut staged3 = StagedFile::create(&other_str, Some(10), OverwritePolicy::Overwrite).await.unwrap();
            staged3.file_mut().write_all(b"part").await.unwrap();
            other_temp = staged3.temp_path().to_path_buf();
            assert!(other_temp.exists());
        }
        assert!(!other_temp.exists(), "未提交的临时文件应被清理");
        assert!(!other.exists());

        // 同步 staging 与提交
        let sync_target = dir.join("sync.bin");
        let sync_str = sync_target.to_string_lossy().to_string();
        {
            use std::io::Write;
            let mut staged = StagedSyncFile::create(&sync_str, Some(4), OverwritePolicy::FailIfExists).unwrap();
            staged.write_all(b"sync").unwrap();
            staged.commit(OverwritePolicy::FailIfExists).unwrap();
        }
        assert_eq!(std::fs::read(&sync_target).unwrap(), b"sync");
        assert!(StagedSyncFile::create(&sync_str, Some(4), OverwritePolicy::FailIfExists).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_staging_paths_random_and_exclusive_reopen_resume() {
        use tokio::io::AsyncWriteExt;
        let dir = unique_temp_dir("exclusive");
        let target = dir.join("rand.bin");
        let target_str = target.to_string_lossy().to_string();
        let p1 = staging_path(&target_str).unwrap();
        let p2 = staging_path(&target_str).unwrap();
        assert_ne!(p1, p2, "staging 路径应随机不可预测");
        assert!(p1.file_name().unwrap().to_string_lossy().ends_with(".tldpart"));

        let mut staged = StagedFile::create(&target_str, Some(4), OverwritePolicy::Overwrite).await.unwrap();
        let temp = staged.temp_path().to_path_buf();
        // O_EXCL：同名文件已存在时独占创建必须失败
        assert!(open_exclusive_staging(&temp).is_err());
        staged.file_mut().write_all(b"data").await.unwrap();
        let kept = staged.persist().await.unwrap();
        assert!(kept.exists(), "persist 后临时文件应保留供续传/重试");
        let resumed = StagedFile::from_existing(kept.clone(), &target_str).unwrap();
        resumed.commit(OverwritePolicy::Overwrite).await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"data");
        assert!(!kept.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_fail_if_exists_commit_does_not_overwrite_existing() {
        let dir = unique_temp_dir("fail_if_exists");
        let target = dir.join("exists.bin");
        std::fs::write(&target, b"keep-me").unwrap();
        let target_str = target.to_string_lossy().to_string();
        let temp = staging_path(&target_str).unwrap();
        std::fs::write(&temp, b"new-data").unwrap();
        assert!(commit_staging_file_sync(&temp, &target_str, OverwritePolicy::FailIfExists).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep-me");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
