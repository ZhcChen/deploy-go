//! 相对目录句柄的受管目录删除。
//!
//! `std::fs::remove_dir_all` 在树内部是相对句柄的，但入口按完整路径打开，`O_NOFOLLOW` 只约束最后一个分量：
//! 祖先目录在检查之后被换成符号链接时仍会被跟随。部署工作目录的祖先（`apps`、`apps/deployments`）
//! 对运行不可信构建的 runner 身份可写，而删除可能由 root（runner broker）执行，所以这里从受信任的根目录起
//! 逐级 `openat(O_NOFOLLOW | O_DIRECTORY)`，之后的枚举与删除全部相对已打开的句柄，不再解析任何完整路径。

use std::{
    ffi::{CStr, CString, OsStr},
    io,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
    time::{Duration, Instant},
};

use nix::{
    dir::{Dir, Type},
    errno::Errno,
    fcntl::{AtFlags, OFlag, open, openat},
    sys::{
        stat::{FileStat, Mode, SFlag, fstat, fstatat, futimens},
        time::TimeSpec,
    },
    unistd::{UnlinkatFlags, unlinkat},
};

/// 同时打开的目录层数上限：每层占用一个句柄，超过即放弃，避免耗尽进程的文件句柄。
pub(crate) const MAX_DEPTH: usize = 256;
/// 每次从目录读取的条目数。每批都从目录开头读起，批太小时超大目录要反复扫过已清空的部分。
const BATCH: usize = 4096;
/// 调用方没有给时限时的默认时限。
const DEFAULT_DEADLINE: Duration = Duration::from_secs(10 * 60);
/// 每轮最多记下多少个子目录名；处理完再扫下一轮，直到扫不出子目录。
const MAX_SCANNED_SUBDIRS: usize = 1024;
/// 一次删除里（整棵树累计）“删完又冒出新条目”或“一轮下来毫无进展”最多容忍几次。
/// 删除按“读一批、删一批、直到读不出条目”进行，有进程不停往树里写时不会自己结束：
/// 超过这个次数就放弃，行为接近只读一趟的 `remove_dir_all`，不靠时限兜底。
const MAX_STALLS: u8 = 3;

#[derive(Debug)]
pub(crate) enum RemoveError {
    /// 目标不存在。
    Missing,
    /// 路径或目标类型不符合调用方要求。
    Rejected(&'static str),
    /// 目标最近仍有改动，未达到调用方要求的最小年龄。
    TooRecent,
    /// 目录层数超过 `MAX_DEPTH`。
    TooDeep,
    /// 树内出现另一个文件系统（挂载点），不跨越。
    CrossDevice,
    /// 超过调用方给定的时限。
    DeadlineExceeded,
    /// 删除期间目录不断出现新条目，或删不出进展。
    Changing,
    Io(io::Error),
}

impl std::fmt::Display for RemoveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => formatter.write_str("目标不存在"),
            Self::Rejected(reason) => write!(formatter, "拒绝删除：{reason}"),
            Self::TooRecent => formatter.write_str("目标未超过保留期"),
            Self::TooDeep => write!(formatter, "目录层数超过 {MAX_DEPTH}"),
            Self::CrossDevice => formatter.write_str("树内存在其他文件系统"),
            Self::DeadlineExceeded => formatter.write_str("超过删除时限"),
            Self::Changing => formatter.write_str("目录在删除期间持续变化"),
            Self::Io(error) => write!(formatter, "{error}"),
        }
    }
}

impl From<Errno> for RemoveError {
    fn from(errno: Errno) -> Self {
        Self::Io(io::Error::from(errno))
    }
}

/// 定位目标阶段的错误：路径上有一级不存在就是“目标不存在”。删除过程中的 `ENOENT` 不走这里。
fn locating(errno: Errno) -> RemoveError {
    if errno == Errno::ENOENT {
        RemoveError::Missing
    } else {
        errno.into()
    }
}

/// 对目标本身的附加要求。只约束 `relative` 的最后一个分量，且在已打开的句柄上核对。
#[derive(Clone, Debug, Default)]
pub(crate) struct Requirements {
    /// 目标必须是目录（符号链接、普通文件一律拒绝）。
    pub directory_only: bool,
    /// 目标必须是目录，且修改时间距今至少这么久。
    pub min_age: Option<Duration>,
    /// 整次删除的时限；不给时为 `DEFAULT_DEADLINE`。
    pub deadline: Option<Instant>,
}

/// 删除 `root` 之下 `relative` 指向的文件、符号链接或整棵目录树。
///
/// `root` 本身必须是受信任的真实目录（最后一个分量不跟随符号链接）；`relative` 的每个分量都以
/// `O_NOFOLLOW | O_DIRECTORY` 打开，任何一级是符号链接都会失败。目标本身只接受目录或普通文件。
pub(crate) fn remove_below(
    root: &Path,
    relative: &Path,
    requirements: &Requirements,
) -> Result<(), RemoveError> {
    let mut names = Vec::new();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(RemoveError::Rejected("路径分量不合法"));
        };
        names.push(c_name(name)?);
    }
    let Some((target, ancestors)) = names.split_last() else {
        return Err(RemoveError::Rejected("不能删除根目录本身"));
    };
    let mut parent = open(root, directory_flags(), Mode::empty()).map_err(locating)?;
    for name in ancestors {
        parent =
            openat(&parent, name.as_c_str(), directory_flags(), Mode::empty()).map_err(locating)?;
    }
    remove_entry(parent.as_fd(), target, requirements)
}

fn remove_entry(
    parent: BorrowedFd<'_>,
    name: &CStr,
    requirements: &Requirements,
) -> Result<(), RemoveError> {
    let listed = fstatat(parent, name, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(locating)?;
    if !is_directory(&listed) {
        // 年龄只在目录上核对：带年龄要求时同样不接受非目录。
        if requirements.directory_only || requirements.min_age.is_some() {
            return Err(RemoveError::Rejected("目标不是目录"));
        }
        // 目标本身只接受普通文件：符号链接、管道等出现在受管位置上说明有人动过，保留现场。
        // （树内部的符号链接与特殊文件照常删除，只是不跟随。）
        if file_kind(&listed) != SFlag::S_IFREG {
            return Err(RemoveError::Rejected("目标不是普通文件或目录"));
        }
        return unlinkat(parent, name, UnlinkatFlags::NoRemoveDir).map_err(locating);
    }
    // 打开之后一切核对都在句柄上做：名字此后再被替换也不影响已经固定下来的这个目录。
    let target = openat(parent, name, directory_flags(), Mode::empty()).map_err(locating)?;
    let opened = fstat(&target)?;
    if !is_directory(&opened) {
        return Err(RemoveError::Rejected("目标不是目录"));
    }
    if let Some(min_age) = requirements.min_age {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let modified = u64::try_from(opened.st_mtime).unwrap_or(0);
        if now.saturating_sub(modified) < min_age.as_secs() {
            return Err(RemoveError::TooRecent);
        }
    }
    let original_mtime = TimeSpec::new(opened.st_mtime, opened.st_mtime_nsec);
    let keep = target.try_clone().map_err(RemoveError::Io)?;
    let deadline = requirements
        .deadline
        .unwrap_or_else(|| Instant::now() + DEFAULT_DEADLINE);
    let outcome = remove_tree(parent, name, target, opened.st_dev, deadline);
    if let Err(error) = &outcome
        && !written_concurrently(error)
    {
        // 删到一半失败会刷新目录的修改时间，按年龄判定的回收会因此再等一个保留期；尽量恢复原值。
        // 失败原因是有人同时在往里写时不恢复：那说明目录正在被使用，新的修改时间才是对的。
        let _ = futimens(&keep, &TimeSpec::UTIME_OMIT, &original_mtime);
    }
    outcome
}

/// 失败是否说明删除期间有别的进程在改这棵树。
fn written_concurrently(error: &RemoveError) -> bool {
    match error {
        RemoveError::Changing => true,
        // 删空之后目录又有内容，或条目在判定类型之后被换成了另一种类型。
        RemoveError::Io(error) => matches!(
            error.raw_os_error(),
            Some(libc::ENOTEMPTY | libc::EEXIST | libc::EISDIR | libc::ENOTDIR)
        ),
        _ => false,
    }
}

struct Level {
    dir: Dir,
    name: CString,
    /// 本轮扫描到、尚未处理的子目录（按名字升序，从末尾取）。
    subdirs: Vec<CString>,
    /// 最近一轮扫描没有扫出子目录：子目录已清空，可以删本层的其余条目。
    subdirs_cleared: bool,
    /// 最近一轮扫描读到了目录末尾，即当时的子目录已全部列出。
    scanned_all: bool,
    /// 本轮扫描到的子目录里是否至少处理掉了一个。
    progressed: bool,
    /// 已经读到过目录末尾并把读到的条目删完。
    drained: bool,
}

impl Level {
    fn new(dir: Dir, name: CString) -> Self {
        Self {
            dir,
            name,
            subdirs: Vec::new(),
            subdirs_cleared: false,
            scanned_all: false,
            progressed: true,
            drained: false,
        }
    }
}

/// 删除已打开的目录 `target` 的全部内容，最后删除它在 `parent` 下的名字。
///
/// 每一层都先清空子目录、最后才删普通条目：中途失败（权限、层数、时限）时，这一层自己的文件还在。
/// 例如任务目录里有删不动的子目录时，不会先把 `journal.json` 删掉、留下一个再也无法判定状态的残骸。
///
/// 没有别的进程在写时，下面标为“停滞”的情况一次都不会出现。有进程持续写入时，停滞累计（整棵树共用）
/// 超过 `MAX_STALLS` 就放弃；写入方若能让某一层始终保有超过一批的条目，则仍要到时限才结束。
fn remove_tree(
    parent: BorrowedFd<'_>,
    name: &CStr,
    target: OwnedFd,
    device: libc::dev_t,
    deadline: Instant,
) -> Result<(), RemoveError> {
    let mut stack = vec![Level::new(Dir::from_fd(target)?, name.to_owned())];
    let mut stalls = 0u8;
    while let Some(level) = stack.last_mut() {
        if Instant::now() >= deadline {
            return Err(RemoveError::DeadlineExceeded);
        }
        // 本轮循环是否出现停滞；一轮最多记一次。
        let mut stalled = false;
        let mut descend = None;
        if !level.subdirs_cleared {
            if level.subdirs.is_empty() {
                // 上一轮扫到的子目录处理完了：再扫一轮，直到扫不出子目录。
                // 上一轮一个都没处理掉，属于停滞。
                stalled |= !level.progressed;
                let (subdirs, reached_end) = scan_subdirs(&mut level.dir)?;
                // 上一轮已经把子目录列全了，现在又有新的：有人在往里写。
                stalled |= level.scanned_all && !subdirs.is_empty();
                level.subdirs = subdirs;
                level.scanned_all = reached_end;
                level.progressed = false;
                // 扫描只在收满上限时提前结束，所以一个都没扫到就是读到了末尾：子目录已清空。
                if level.subdirs.is_empty() {
                    level.subdirs_cleared = true;
                    level.progressed = true;
                }
            }
            if let Some(entry) = level.subdirs.pop() {
                let here = level.dir.as_fd();
                // 空目录直接删除，省一次打开。
                match unlinkat(here, entry.as_c_str(), UnlinkatFlags::RemoveDir) {
                    Ok(()) | Err(Errno::ENOENT) => level.progressed = true,
                    // 已不是目录：留给后面按普通条目处理。
                    Err(Errno::ENOTDIR) => {}
                    Err(Errno::ENOTEMPTY | Errno::EEXIST) => {
                        match openat(here, entry.as_c_str(), directory_flags(), Mode::empty()) {
                            Ok(child) => {
                                // 挂载点在上面的删除尝试里已经以 `EBUSY` 失败；这里拦的是
                                // 不是挂载点、设备号却不同的子目录（如 btrfs 子卷）。
                                if fstat(&child)?.st_dev != device {
                                    return Err(RemoveError::CrossDevice);
                                }
                                level.progressed = true;
                                descend = Some((child, entry));
                            }
                            Err(Errno::ENOENT) => level.progressed = true,
                            // 被换成了符号链接等非目录：不跟随，留给后面按普通条目处理。
                            Err(Errno::ENOTDIR | Errno::ELOOP) => {}
                            Err(errno) => return Err(errno.into()),
                        }
                    }
                    Err(errno) => return Err(errno.into()),
                }
            }
        } else {
            // 子目录已清空：分批删除剩余条目。迭代器结束时会回到目录开头，每一批都从头读，
            // 已删除的条目自然不再出现。
            let (entries, reached_end) = read_batch(&mut level.dir, BATCH, false)?;
            if entries.is_empty() && reached_end {
                let finished = stack.pop().expect("循环条件保证栈非空");
                let outer = stack.last().map_or(parent, |level| level.dir.as_fd());
                // 关闭句柄后再删除目录本身。
                let Level { dir, name, .. } = finished;
                drop(dir);
                match unlinkat(outer, name.as_c_str(), UnlinkatFlags::RemoveDir) {
                    Ok(()) | Err(Errno::ENOENT) => continue,
                    Err(errno) => return Err(errno.into()),
                }
            }
            // 读到过末尾并删完之后又有条目：有人在往里写。
            stalled |= level.drained;
            let here = level.dir.as_fd();
            let (mut removed, mut found_subdir) = (0usize, false);
            for (entry, directory) in entries {
                if directory {
                    found_subdir = true;
                    continue;
                }
                match unlinkat(here, entry.as_c_str(), UnlinkatFlags::NoRemoveDir) {
                    Ok(()) => removed += 1,
                    Err(Errno::ENOENT) => {}
                    Err(errno) => return Err(errno.into()),
                }
            }
            #[cfg(test)]
            tests::after_batch();
            if found_subdir {
                // 子目录清空之后又出现了子目录：回去先清子目录。
                level.subdirs_cleared = false;
                level.scanned_all = false;
                level.progressed = true;
                stalled = true;
            } else if removed == 0 {
                stalled = true;
            } else if reached_end {
                level.drained = true;
            }
        }
        if stalled {
            stalls += 1;
            if stalls > MAX_STALLS {
                return Err(RemoveError::Changing);
            }
        }
        if let Some((child, entry)) = descend {
            if stack.len() >= MAX_DEPTH {
                return Err(RemoveError::TooDeep);
            }
            stack.push(Level::new(Dir::from_fd(child)?, entry));
        }
    }
    Ok(())
}

/// 从目录开头列出子目录名（升序），最多 `MAX_SCANNED_SUBDIRS` 个；同时返回是否读到了目录末尾。
fn scan_subdirs(dir: &mut Dir) -> Result<(Vec<CString>, bool), RemoveError> {
    let (entries, reached_end) = read_batch(dir, MAX_SCANNED_SUBDIRS, true)?;
    let mut names: Vec<CString> = entries.into_iter().map(|(name, _)| name).collect();
    names.sort();
    Ok((names, reached_end))
}

/// 从目录开头读取条目，返回（名字，是否目录）与是否读到了目录末尾。
///
/// 已知局限：nix 0.30 的目录迭代器把 `readdir_r` 的出错返回当成目录结束，读目录中途出错（如磁盘 `EIO`）时
/// 这里会误以为读到了末尾。结果是本次删除在最后删除目录本身时以“目录非空”失败，不会越出目标树，也不会误报成功。
///
/// `directories_only` 时只收目录。文件系统没有在目录项里给出类型时当场查询，只有收下的条目才计入 `limit`：
/// 所以没收满就返回一定是读到了末尾。
fn read_batch(
    dir: &mut Dir,
    limit: usize,
    directories_only: bool,
) -> Result<(Vec<(CString, bool)>, bool), RemoveError> {
    // 迭代期间 `dir` 被独占借用，查询类型用它的一个副本句柄（与目录流共享同一个打开的目录）。
    let probe = dir.as_fd().try_clone_to_owned().map_err(RemoveError::Io)?;
    let mut entries = Vec::new();
    let mut iterator = dir.iter();
    loop {
        if entries.len() >= limit {
            return Ok((entries, false));
        }
        let Some(entry) = iterator.next() else {
            return Ok((entries, true));
        };
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let directory = match entry_type(&entry) {
            Some(Type::Directory) => true,
            Some(_) => false,
            None => match fstatat(&probe, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(stat) => is_directory(&stat),
                Err(Errno::ENOENT) => continue,
                Err(errno) => return Err(errno.into()),
            },
        };
        if directory || !directories_only {
            entries.push((name.to_owned(), directory));
        }
    }
}

fn entry_type(entry: &nix::dir::Entry) -> Option<Type> {
    #[cfg(test)]
    if tests::directory_entry_types_hidden() {
        return None;
    }
    entry.file_type()
}

fn directory_flags() -> OFlag {
    OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
}

fn file_kind(stat: &FileStat) -> SFlag {
    SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT
}

fn is_directory(stat: &FileStat) -> bool {
    file_kind(stat) == SFlag::S_IFDIR
}

fn c_name(name: &OsStr) -> Result<CString, RemoveError> {
    CString::new(name.as_bytes()).map_err(|_| RemoveError::Rejected("路径分量不合法"))
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink, path::PathBuf};

    use super::*;

    thread_local! {
        /// 测试用：每删完一批条目后调用，用来确定性地模拟“另一个进程正好在这时写入”。
        static AFTER_BATCH: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
            const { std::cell::RefCell::new(None) };
    }

    thread_local! {
        /// 测试用：模拟不在目录项里给出类型的文件系统。
        static HIDE_ENTRY_TYPES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    pub(super) fn directory_entry_types_hidden() -> bool {
        HIDE_ENTRY_TYPES.with(std::cell::Cell::get)
    }

    /// 分别在“目录项带类型”和“目录项不带类型”两种文件系统行为下执行同一段检查。
    fn with_and_without_entry_types(check: impl Fn()) {
        for hidden in [false, true] {
            HIDE_ENTRY_TYPES.with(|flag| flag.set(hidden));
            check();
        }
        HIDE_ENTRY_TYPES.with(|flag| flag.set(false));
    }

    pub(super) fn after_batch() {
        AFTER_BATCH.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook();
            }
        });
    }

    fn set_mtime(path: &Path, seconds: i64) {
        let file = fs::File::open(path).unwrap();
        let time = TimeSpec::new(seconds, 0);
        futimens(&file, &time, &time).unwrap();
    }

    fn mtime(path: &Path) -> i64 {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(path).unwrap().mtime()
    }

    /// 受管根目录与一个不属于它的目录；后者里的内容在任何情况下都不能被删。
    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("root");
        let outside = directory.path().join("outside");
        fs::create_dir_all(root.join("apps").join("deployments")).unwrap();
        fs::create_dir_all(outside.join("victim")).unwrap();
        fs::write(outside.join("victim").join("keep"), "x").unwrap();
        (directory, root, outside)
    }

    fn deployment(root: &Path, name: &str) -> PathBuf {
        let path = root.join("apps").join("deployments").join(name);
        fs::create_dir_all(path.join("checkout").join("src")).unwrap();
        fs::write(
            path.join("checkout").join("src").join("main.rs"),
            "fn main() {}",
        )
        .unwrap();
        fs::write(path.join("notes"), "x").unwrap();
        path
    }

    fn relative(name: &str) -> PathBuf {
        Path::new("apps").join("deployments").join(name)
    }

    #[test]
    fn removes_a_whole_tree_without_following_links_inside_it() {
        with_and_without_entry_types(|| {
            let (_directory, root, outside) = fixture();
            let target = deployment(&root, "victim");
            symlink(outside.join("victim"), target.join("checkout").join("link")).unwrap();
            symlink(
                outside.join("victim").join("keep"),
                target.join("file-link"),
            )
            .unwrap();
            let sibling = deployment(&root, "sibling");

            remove_below(&root, &relative("victim"), &Requirements::default()).unwrap();

            assert!(!target.exists());
            assert!(sibling.join("notes").is_file());
            assert!(outside.join("victim").join("keep").is_file());
        });
    }

    #[test]
    fn the_target_itself_must_be_a_directory_or_a_regular_file() {
        let (_directory, root, outside) = fixture();
        let base = root.join("apps").join("deployments");
        let link = base.join("victim");
        symlink(outside.join("victim"), &link).unwrap();
        let pipe = base.join("pipe");
        nix::unistd::mkfifo(&pipe, Mode::from_bits_truncate(0o600)).unwrap();
        let plain = base.join("plain");
        fs::write(&plain, "x").unwrap();
        let strict = Requirements {
            directory_only: true,
            ..Requirements::default()
        };
        for name in ["victim", "pipe"] {
            for requirements in [&strict, &Requirements::default()] {
                assert!(
                    matches!(
                        remove_below(&root, &relative(name), requirements),
                        Err(RemoveError::Rejected(_))
                    ),
                    "{name}"
                );
            }
        }
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(fs::symlink_metadata(&pipe).is_ok());
        assert!(outside.join("victim").join("keep").is_file());

        assert!(matches!(
            remove_below(&root, &relative("plain"), &strict),
            Err(RemoveError::Rejected(_))
        ));
        assert!(plain.is_file());
        remove_below(&root, &relative("plain"), &Requirements::default()).unwrap();
        assert!(!plain.exists());
    }

    #[test]
    fn a_symlink_ancestor_is_never_followed() {
        let (_directory, root, outside) = fixture();
        // apps/deployments 被换成指向外部目录的符号链接：外部恰好有同名目录。
        fs::remove_dir(root.join("apps").join("deployments")).unwrap();
        symlink(&outside, root.join("apps").join("deployments")).unwrap();
        assert!(remove_below(&root, &relative("victim"), &Requirements::default()).is_err());
        assert!(outside.join("victim").join("keep").is_file());

        // 受管根目录自己是符号链接同样拒绝。
        let alias = outside.parent().unwrap().join("alias");
        symlink(&outside, &alias).unwrap();
        assert!(remove_below(&alias, Path::new("victim"), &Requirements::default()).is_err());
        assert!(outside.join("victim").join("keep").is_file());
    }

    #[test]
    fn rejects_paths_that_are_not_plain_names_below_the_root() {
        let (_directory, root, outside) = fixture();
        for bad in ["", "..", "apps/../../outside/victim", "/etc"] {
            assert!(
                matches!(
                    remove_below(&root, Path::new(bad), &Requirements::default()),
                    Err(RemoveError::Rejected(_))
                ),
                "{bad}"
            );
        }
        assert!(matches!(
            remove_below(&root, &relative("absent"), &Requirements::default()),
            Err(RemoveError::Missing)
        ));
        assert!(root.join("apps").join("deployments").is_dir());
        assert!(outside.join("victim").join("keep").is_file());
    }

    #[test]
    fn minimum_age_is_checked_on_the_directory_itself() {
        let (_directory, root, _outside) = fixture();
        let fresh = deployment(&root, "fresh");
        let old = deployment(&root, "old");
        set_mtime(&old, 0);
        let aged = Requirements {
            directory_only: true,
            min_age: Some(Duration::from_secs(3600)),
            ..Requirements::default()
        };
        assert!(matches!(
            remove_below(&root, &relative("fresh"), &aged),
            Err(RemoveError::TooRecent)
        ));
        assert!(fresh.join("checkout").join("src").join("main.rs").is_file());
        remove_below(&root, &relative("old"), &aged).unwrap();
        assert!(!old.exists());

        // 年龄只能在目录上核对：带年龄要求时不删除普通文件，哪怕没有单独要求“必须是目录”。
        let file = root.join("apps").join("deployments").join("plain");
        fs::write(&file, "x").unwrap();
        set_mtime(&file, 0);
        let aged_any = Requirements {
            min_age: Some(Duration::from_secs(3600)),
            ..Requirements::default()
        };
        assert!(matches!(
            remove_below(&root, &relative("plain"), &aged_any),
            Err(RemoveError::Rejected(_))
        ));
        assert!(file.is_file());
    }

    #[test]
    fn large_directories_are_removed_across_batches() {
        with_and_without_entry_types(|| {
            let (_directory, root, _outside) = fixture();
            let target = deployment(&root, "big");
            for index in 0..(BATCH * 2 + 17) {
                fs::write(target.join(format!("file-{index}")), "x").unwrap();
            }
            // 子目录数远超单轮扫描上限：分多轮扫描是正常情况，不能被当成“目录持续变化”。
            for index in 0..(MAX_SCANNED_SUBDIRS * (MAX_STALLS as usize + 2) + 9) {
                let sub = target.join(format!("dir-{index}"));
                fs::create_dir(&sub).unwrap();
                if index % 2 == 0 {
                    fs::write(sub.join("inner"), "x").unwrap();
                }
            }
            remove_below(&root, &relative("big"), &Requirements::default()).unwrap();
            assert!(!target.exists());
        });
    }

    fn nested(base: &Path, levels: usize) {
        let mut path = base.to_path_buf();
        for _ in 0..levels {
            path.push("d");
        }
        fs::create_dir_all(path).unwrap();
    }

    #[test]
    fn depth_is_bounded_and_a_failed_removal_restores_the_modification_time() {
        with_and_without_entry_types(|| {
            let (_directory, root, _outside) = fixture();
            let base = root.join("apps").join("deployments");
            // 最里面的空目录由上一层直接删除，不占句柄：目标之下套 MAX_DEPTH 层刚好用满上限。
            fs::create_dir(base.join("ok")).unwrap();
            nested(&base.join("ok"), MAX_DEPTH);
            remove_below(&root, &relative("ok"), &Requirements::default()).unwrap();
            assert!(!base.join("ok").exists());

            // 子目录按名字从大到小处理：`z_empty` 先被删掉（顶层因此被改动），然后在 `a_deep` 里超出层数。
            let deep = base.join("deep");
            fs::create_dir_all(deep.join("z_empty")).unwrap();
            fs::create_dir(deep.join("a_deep")).unwrap();
            nested(&deep.join("a_deep"), MAX_DEPTH);
            fs::write(deep.join("journal.json"), "{}").unwrap();
            set_mtime(&deep, 1_000);
            assert!(matches!(
                remove_below(&root, &relative("deep"), &Requirements::default()),
                Err(RemoveError::TooDeep)
            ));
            assert!(!deep.join("z_empty").exists());
            assert!(deep.join("a_deep").join("d").is_dir());
            // 子目录没清完之前不动这一层的文件：失败后目录仍能靠它自己的文件判定状态。
            assert!(deep.join("journal.json").is_file());
            // 修改时间恢复成原值：否则按年龄判定的回收会把它当成“刚用过”，再等一个保留期。
            assert_eq!(mtime(&deep), 1_000);
        });
    }

    #[test]
    fn an_expired_deadline_stops_before_deleting_anything() {
        let (_directory, root, _outside) = fixture();
        let target = deployment(&root, "slow");
        let expired = Requirements {
            deadline: Some(Instant::now()),
            ..Requirements::default()
        };
        assert!(matches!(
            remove_below(&root, &relative("slow"), &expired),
            Err(RemoveError::DeadlineExceeded)
        ));
        assert!(target.join("notes").is_file());
        assert!(
            target
                .join("checkout")
                .join("src")
                .join("main.rs")
                .is_file()
        );
    }

    /// 有进程不停往树里写新条目时，删除不能一直做下去：不等时限，发现目录持续变化就放弃。
    /// 这里在每删完一批之后注入一个新条目，等价于写入方每次都抢在下一次读目录之前。
    #[test]
    fn removal_gives_up_when_new_entries_keep_appearing() {
        with_and_without_entry_types(|| {
            for subdirectories in [false, true] {
                let (_directory, root, _outside) = fixture();
                let target = deployment(&root, "busy");
                set_mtime(&target, 1_000);
                let mut written = 0u32;
                AFTER_BATCH.with(|hook| {
                    let target = target.clone();
                    *hook.borrow_mut() = Some(Box::new(move || {
                        written += 1;
                        let entry = target.join(format!("late-{written}"));
                        if subdirectories {
                            fs::create_dir(&entry).unwrap();
                            fs::write(entry.join("inner"), "x").unwrap();
                        } else {
                            fs::write(&entry, "x").unwrap();
                        }
                    }));
                });
                let started = Instant::now();
                let outcome = remove_below(
                    &root,
                    &relative("busy"),
                    &Requirements {
                        deadline: Some(started + Duration::from_secs(3)),
                        ..Requirements::default()
                    },
                );
                AFTER_BATCH.with(|hook| *hook.borrow_mut() = None);
                assert!(
                    matches!(outcome, Err(RemoveError::Changing)),
                    "子目录={subdirectories}：{outcome:?}"
                );
                // 原有的子目录已经删掉。新出现的是文件时，原有文件也删完了；新出现的是子目录时，
                // 子目录一直清不完，还没轮到删本层的文件就放弃了。
                assert!(!target.join("checkout").exists());
                assert_eq!(target.join("notes").exists(), subdirectories);
                assert!(target.is_dir());
                // 目录正在被使用：不能把修改时间改回旧值，否则下一轮仍会把它当成过期。
                assert_ne!(mtime(&target), 1_000, "子目录={subdirectories}");
            }
        });
    }

    #[test]
    fn concurrent_write_failures_are_told_apart_from_other_failures() {
        assert!(written_concurrently(&RemoveError::Changing));
        assert!(written_concurrently(&RemoveError::Io(
            io::Error::from_raw_os_error(libc::ENOTEMPTY)
        )));
        for other in [
            RemoveError::TooDeep,
            RemoveError::DeadlineExceeded,
            RemoveError::CrossDevice,
            RemoveError::Io(io::Error::from_raw_os_error(libc::EACCES)),
        ] {
            assert!(!written_concurrently(&other), "{other:?}");
        }
    }
}
