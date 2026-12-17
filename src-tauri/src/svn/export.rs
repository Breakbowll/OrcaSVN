use super::executor::{execute_svn, execute_svn_to_file, SvnError};
use super::operations::info;
use quick_xml::events::Event;
use quick_xml::Reader;
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeKind {
    File,
    Directory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChangeAction {
    Add,
    Delete,
    Modify,
    Replace,
}

impl ChangeAction {
    fn parse(value: &str) -> Result<Self, SvnError> {
        match value {
            "A" => Ok(Self::Add),
            "D" => Ok(Self::Delete),
            "M" => Ok(Self::Modify),
            "R" => Ok(Self::Replace),
            _ => Err(SvnError::ParseError(format!(
                "无法识别提交中的路径操作：{value}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChangedPath {
    path: String,
    action: ChangeAction,
    kind: NodeKind,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ListedTree {
    files: BTreeSet<String>,
    directories: BTreeSet<String>,
}

#[derive(Debug, Default)]
struct CollectedChanges {
    target_files: BTreeSet<String>,
    previous_files: BTreeSet<String>,
    target_directories: BTreeSet<String>,
    previous_directories: BTreeSet<String>,
}

#[derive(Debug)]
struct PlannedFile {
    repository_path: String,
    content_path: PathBuf,
    record_path: PathBuf,
}

#[derive(Debug)]
struct PlannedDeletedFile {
    repository_path: String,
    record_path: PathBuf,
}

#[derive(Debug)]
struct PlannedDirectory {
    repository_path: String,
    exists_at_target: bool,
}

#[derive(Debug)]
struct ExportPlan {
    files: Vec<PlannedFile>,
    deleted_files: Vec<PlannedDeletedFile>,
    directories: Vec<PlannedDirectory>,
    directory_record: Option<PathBuf>,
}

pub async fn export_revision(
    workspace_path: &str,
    revision: u64,
    parent_directory: &str,
    folder_name: &str,
) -> Result<String, SvnError> {
    if revision == 0 {
        return Err(SvnError::InvalidArguments("不能导出版本 0".to_string()));
    }
    let folder_name = validate_folder_name(folder_name)?;
    let parent = validate_parent_directory(parent_directory)?;
    let workspace_info = info(workspace_path).await?;
    let repository_root = workspace_info.repository_root.trim_end_matches('/');
    let workspace_url = workspace_info.url.trim_end_matches('/');
    if repository_root.is_empty() {
        return Err(SvnError::InvalidArguments(
            "无法确定当前工作区的仓库地址".to_string(),
        ));
    }

    let changed_paths = fetch_changed_paths(workspace_url, revision, workspace_path).await?;
    let collected =
        collect_changes(repository_root, workspace_path, revision, &changed_paths).await?;
    let plan = build_export_plan(collected)?;
    let staging = create_staging_directory(&parent)?;
    let _cleanup = StagingCleanup(staging.clone());

    if !plan.files.is_empty() {
        for file in &plan.files {
            let destination = staging.join(&file.content_path);
            export_file(
                repository_root,
                &file.repository_path,
                revision,
                &destination,
                workspace_path,
            )
            .await?;
        }
        for file in &plan.files {
            let record = staging.join(&file.record_path);
            write_file_diff(
                repository_root,
                &file.repository_path,
                revision,
                &record,
                workspace_path,
            )
            .await?;
        }
    }

    if !plan.deleted_files.is_empty() {
        for file in &plan.deleted_files {
            let record = staging.join(&file.record_path);
            write_file_diff(
                repository_root,
                &file.repository_path,
                revision,
                &record,
                workspace_path,
            )
            .await?;
        }
    }

    if let Some(record_name) = &plan.directory_record {
        let record = staging.join(record_name);
        let directory_diff = create_temp_file(&staging, "directory-diff")?;
        for directory in &plan.directories {
            write_directory_diff(
                repository_root,
                &directory.repository_path,
                revision,
                &directory_diff,
                workspace_path,
            )
            .await?;
            let has_diff = fs::metadata(&directory_diff)
                .map(|value| value.len() > 0)
                .unwrap_or(false);
            if fs::metadata(&record).map(|value| value.len()).unwrap_or(0) > 0 {
                OpenOptions::new()
                    .append(true)
                    .open(&record)
                    .and_then(|mut file| file.write_all(b"\n"))
                    .map_err(export_io_error)?;
            }
            let mut output = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&record)
                .map_err(export_io_error)?;
            if has_diff {
                let mut input = fs::File::open(&directory_diff).map_err(export_io_error)?;
                io::copy(&mut input, &mut output).map_err(export_io_error)?;
            } else {
                let label = if directory.exists_at_target {
                    "目录新增或变更"
                } else {
                    "目录删除"
                };
                writeln!(
                    output,
                    "{label}（SVN 无文本差异）：{}",
                    directory.repository_path
                )
                .map_err(export_io_error)?;
            }
        }
        fs::remove_file(directory_diff).map_err(export_io_error)?;
    }

    for file in &plan.files {
        normalize_record_file(&staging.join(&file.record_path))?;
    }
    for file in &plan.deleted_files {
        normalize_record_file(&staging.join(&file.record_path))?;
    }
    if let Some(record_name) = &plan.directory_record {
        normalize_record_file(&staging.join(record_name))?;
    }

    let destination = publish_directory(&staging, &parent, &folder_name)?;
    Ok(crate::strip_verbatim_prefix(&destination.to_string_lossy()))
}

async fn fetch_changed_paths(
    workspace_url: &str,
    revision: u64,
    workspace_path: &str,
) -> Result<Vec<ChangedPath>, SvnError> {
    let target = revision_log_target(workspace_url, revision)?;
    let args = vec![
        "log".to_string(),
        "--xml".to_string(),
        "--verbose".to_string(),
        "-c".to_string(),
        revision.to_string(),
        target,
    ];
    let output = run_svn(&args, workspace_path).await?;
    parse_log_changes(&output, revision)
}

async fn collect_changes(
    repository_root: &str,
    workspace_path: &str,
    revision: u64,
    changed_paths: &[ChangedPath],
) -> Result<CollectedChanges, SvnError> {
    let mut changes = CollectedChanges::default();
    let previous_revision = revision.checked_sub(1);

    for changed in changed_paths {
        let path = normalize_repository_path(&changed.path)?;
        match changed.kind {
            NodeKind::File => match changed.action {
                ChangeAction::Delete => {
                    changes.previous_files.insert(path);
                }
                _ => {
                    changes.target_files.insert(path);
                }
            },
            NodeKind::Directory => {
                if matches!(changed.action, ChangeAction::Delete) {
                    changes.previous_directories.insert(path.clone());
                } else {
                    changes.target_directories.insert(path.clone());
                }

                if matches!(changed.action, ChangeAction::Add | ChangeAction::Replace) {
                    let listed =
                        list_tree(repository_root, &path, revision, workspace_path).await?;
                    merge_listing(&mut changes, &path, listed, true)?;
                }
                if matches!(changed.action, ChangeAction::Delete | ChangeAction::Replace) {
                    if let Some(previous_revision) = previous_revision {
                        let listed =
                            list_tree(repository_root, &path, previous_revision, workspace_path)
                                .await?;
                        merge_listing(&mut changes, &path, listed, false)?;
                    }
                }
            }
        }
    }

    Ok(changes)
}

fn merge_listing(
    changes: &mut CollectedChanges,
    directory: &str,
    listed: ListedTree,
    target: bool,
) -> Result<(), SvnError> {
    for file in listed.files {
        let path = join_repository_paths(directory, &file)?;
        if target {
            changes.target_files.insert(path);
        } else {
            changes.previous_files.insert(path);
        }
    }
    for child in listed.directories {
        let path = join_repository_paths(directory, &child)?;
        if target {
            changes.target_directories.insert(path);
        } else {
            changes.previous_directories.insert(path);
        }
    }
    Ok(())
}

async fn list_tree(
    repository_root: &str,
    repository_path: &str,
    revision: u64,
    workspace_path: &str,
) -> Result<ListedTree, SvnError> {
    let target = revision_url(repository_root, repository_path, revision)?;
    let args = vec![
        "list".to_string(),
        "--xml".to_string(),
        "-R".to_string(),
        target,
    ];
    let output = run_svn(&args, workspace_path).await?;
    parse_list_xml(&output)
}

fn build_export_plan(changes: CollectedChanges) -> Result<ExportPlan, SvnError> {
    let mut occupied = PathTree::default();
    let mut present = Vec::new();
    for repository_path in &changes.target_files {
        let relative = relative_repository_path(repository_path)?;
        let file_name = relative.file_name().ok_or_else(|| {
            SvnError::InvalidArguments(format!("无效的导出文件：{repository_path}"))
        })?;
        let content_path = occupied.unique_file(Path::new(file_name))?;
        present.push((repository_path.clone(), content_path));
    }

    let mut files = Vec::with_capacity(present.len());
    for (repository_path, content_path) in present {
        let record_path = occupied.unique_file(&append_txt(&content_path))?;
        files.push(PlannedFile {
            repository_path,
            content_path,
            record_path,
        });
    }

    let deleted_paths: Vec<(String, PathBuf)> = changes
        .previous_files
        .iter()
        .filter(|path| !changes.target_files.contains(*path))
        .map(|path| {
            let relative = relative_repository_path(path)?;
            Ok((path.clone(), relative))
        })
        .collect::<Result<_, SvnError>>()?;
    let mut deleted_files = Vec::with_capacity(deleted_paths.len());
    for (repository_path, relative) in deleted_paths {
        let file_name = relative.file_name().ok_or_else(|| {
            SvnError::InvalidArguments(format!("无效的导出文件：{repository_path}"))
        })?;
        let record_path = occupied.unique_file(&append_txt(Path::new(file_name)))?;
        deleted_files.push(PlannedDeletedFile {
            repository_path,
            record_path,
        });
    }

    let mut directories = Vec::new();
    for repository_path in &changes.target_directories {
        directories.push(PlannedDirectory {
            repository_path: repository_path.clone(),
            exists_at_target: true,
        });
    }
    for repository_path in &changes.previous_directories {
        if !changes.target_directories.contains(repository_path) {
            directories.push(PlannedDirectory {
                repository_path: repository_path.clone(),
                exists_at_target: false,
            });
        }
    }
    directories.sort_by(|left, right| left.repository_path.cmp(&right.repository_path));
    let directory_record = if directories.is_empty() {
        None
    } else {
        Some(occupied.unique_file(Path::new("目录变更.txt"))?)
    };

    Ok(ExportPlan {
        files,
        deleted_files,
        directories,
        directory_record,
    })
}

async fn export_file(
    repository_root: &str,
    repository_path: &str,
    revision: u64,
    destination: &Path,
    workspace_path: &str,
) -> Result<(), SvnError> {
    let target = revision_url(repository_root, repository_path, revision)?;
    let destination = destination
        .to_str()
        .ok_or_else(|| SvnError::InvalidArguments("导出路径不是有效的 UTF-8 路径".to_string()))?;
    let args = vec![
        "export".to_string(),
        "--force".to_string(),
        "--ignore-externals".to_string(),
        "-r".to_string(),
        revision.to_string(),
        target,
        destination.to_string(),
    ];
    run_svn(&args, workspace_path).await?;
    Ok(())
}

async fn write_file_diff(
    repository_root: &str,
    repository_path: &str,
    revision: u64,
    destination: &Path,
    workspace_path: &str,
) -> Result<(), SvnError> {
    let previous_revision = revision
        .checked_sub(1)
        .ok_or_else(|| SvnError::InvalidArguments("首次提交没有可比较的上一版本".to_string()))?;
    let old_target = revision_url(repository_root, repository_path, previous_revision)?;
    let new_target = revision_url(repository_root, repository_path, revision)?;
    let args = vec![
        "diff".to_string(),
        "--old".to_string(),
        old_target,
        "--new".to_string(),
        new_target,
    ];
    run_svn_to_file(&args, workspace_path, destination).await
}

async fn write_directory_diff(
    repository_root: &str,
    repository_path: &str,
    revision: u64,
    destination: &Path,
    workspace_path: &str,
) -> Result<(), SvnError> {
    let previous_revision = revision
        .checked_sub(1)
        .ok_or_else(|| SvnError::InvalidArguments("首次提交没有可比较的上一版本".to_string()))?;
    let old_target = revision_url(repository_root, repository_path, previous_revision)?;
    let new_target = revision_url(repository_root, repository_path, revision)?;
    let args = vec![
        "diff".to_string(),
        "--depth".to_string(),
        "empty".to_string(),
        "--old".to_string(),
        old_target,
        "--new".to_string(),
        new_target,
    ];
    run_svn_to_file(&args, workspace_path, destination).await
}

async fn run_svn(args: &[String], workspace_path: &str) -> Result<String, SvnError> {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    execute_svn(&refs, Some(workspace_path)).await
}

async fn run_svn_to_file(
    args: &[String],
    workspace_path: &str,
    destination: &Path,
) -> Result<(), SvnError> {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    execute_svn_to_file(&refs, Some(workspace_path), destination).await
}

fn parse_log_changes(xml: &str, expected_revision: u64) -> Result<Vec<ChangedPath>, SvnError> {
    let mut reader = Reader::from_str(xml);
    let mut buffer = Vec::new();
    let mut paths = Vec::new();
    let mut revision = None;
    let mut in_path = false;
    let mut path_text = String::new();
    let mut action = None;
    let mut kind = None;
    let mut entries = 0;

    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Start(event)) if event.name().as_ref() == b"logentry" => {
                entries += 1;
                revision = xml_attribute(&event, b"revision")?.and_then(|value| value.parse().ok());
            }
            Ok(Event::Start(event)) if event.name().as_ref() == b"path" => {
                in_path = true;
                path_text.clear();
                action = xml_attribute(&event, b"action")?
                    .map(|value| ChangeAction::parse(&value))
                    .transpose()?;
                kind = xml_attribute(&event, b"kind")?
                    .map(|value| match value.as_str() {
                        "file" => Ok(NodeKind::File),
                        "dir" => Ok(NodeKind::Directory),
                        _ => Err(SvnError::ParseError(format!(
                            "无法识别提交中的节点类型：{value}"
                        ))),
                    })
                    .transpose()?;
            }
            Ok(Event::Text(event)) if in_path => {
                let text = event
                    .unescape()
                    .map_err(|error| SvnError::ParseError(error.to_string()))?;
                path_text.push_str(&text);
            }
            Ok(Event::End(event)) if event.name().as_ref() == b"path" => {
                in_path = false;
                let action = action
                    .take()
                    .ok_or_else(|| SvnError::ParseError("提交中的路径缺少操作类型".to_string()))?;
                let kind = kind
                    .take()
                    .ok_or_else(|| SvnError::ParseError("提交中的路径缺少节点类型".to_string()))?;
                paths.push(ChangedPath {
                    path: path_text.clone(),
                    action,
                    kind,
                });
            }
            Ok(Event::Eof) => break,
            Err(error) => return Err(SvnError::ParseError(error.to_string())),
            _ => {}
        }
        buffer.clear();
    }

    if entries != 1 || revision != Some(expected_revision) {
        return Err(SvnError::ParseError(format!(
            "SVN 日志没有返回版本 {expected_revision}"
        )));
    }
    Ok(paths)
}

fn parse_list_xml(xml: &str) -> Result<ListedTree, SvnError> {
    let mut reader = Reader::from_str(xml);
    let mut buffer = Vec::new();
    let mut tree = ListedTree::default();
    let mut in_entry = false;
    let mut in_name = false;
    let mut entry_kind = None;
    let mut name = String::new();

    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Start(event)) if event.name().as_ref() == b"entry" => {
                in_entry = true;
                entry_kind = xml_attribute(&event, b"kind")?;
                name.clear();
            }
            Ok(Event::Start(event)) if in_entry && event.name().as_ref() == b"name" => {
                in_name = true;
                name.clear();
            }
            Ok(Event::Text(event)) if in_name => {
                let text = event
                    .unescape()
                    .map_err(|error| SvnError::ParseError(error.to_string()))?;
                name.push_str(&text);
            }
            Ok(Event::End(event)) if event.name().as_ref() == b"name" => {
                in_name = false;
            }
            Ok(Event::End(event)) if event.name().as_ref() == b"entry" => {
                match entry_kind.as_deref() {
                    Some("file") => {
                        tree.files.insert(name.clone());
                    }
                    Some("dir") => {
                        tree.directories
                            .insert(name.trim_end_matches('/').to_string());
                    }
                    _ => {}
                }
                in_entry = false;
                entry_kind = None;
                name.clear();
            }
            Ok(Event::Eof) => break,
            Err(error) => return Err(SvnError::ParseError(error.to_string())),
            _ => {}
        }
        buffer.clear();
    }
    Ok(tree)
}

fn xml_attribute(
    event: &quick_xml::events::BytesStart<'_>,
    name: &[u8],
) -> Result<Option<String>, SvnError> {
    for attribute in event.attributes() {
        let attribute = attribute.map_err(|error| SvnError::ParseError(error.to_string()))?;
        if attribute.key.as_ref() == name {
            let value = attribute
                .unescape_value()
                .map_err(|error| SvnError::ParseError(error.to_string()))?;
            return Ok(Some(value.into_owned()));
        }
    }
    Ok(None)
}

fn revision_url(
    repository_root: &str,
    repository_path: &str,
    revision: u64,
) -> Result<String, SvnError> {
    let repository_root = repository_root.trim_end_matches('/');
    if repository_root.is_empty() {
        return Err(SvnError::InvalidArguments("仓库地址为空".to_string()));
    }
    let path = normalize_repository_path(repository_path)?;
    let encoded = percent_encode_path(&path);
    Ok(if path == "/" {
        format!("{repository_root}@{revision}")
    } else {
        format!("{repository_root}{encoded}@{revision}")
    })
}

fn revision_log_target(workspace_url: &str, revision: u64) -> Result<String, SvnError> {
    let workspace_url = workspace_url.trim_end_matches('/');
    if workspace_url.is_empty() {
        return Err(SvnError::InvalidArguments(
            "无法确定当前工作区的仓库地址".to_string(),
        ));
    }
    Ok(format!("{workspace_url}@{revision}"))
}

fn percent_encode_path(path: &str) -> String {
    let mut encoded = String::new();
    for &byte in path.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn normalize_repository_path(path: &str) -> Result<String, SvnError> {
    if path.is_empty() || path.contains('\0') || path.contains('\\') {
        return Err(SvnError::InvalidArguments(format!(
            "无效的仓库路径：{path}"
        )));
    }
    let without_leading = path.strip_prefix('/').unwrap_or(path);
    let without_trailing = without_leading.strip_suffix('/').unwrap_or(without_leading);
    if without_trailing.is_empty() {
        return Ok("/".to_string());
    }
    let mut segments = Vec::new();
    for segment in without_trailing.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(SvnError::InvalidArguments(format!(
                "无效的仓库路径：{path}"
            )));
        }
        segments.push(segment);
    }
    Ok(format!("/{}", segments.join("/")))
}

fn join_repository_paths(parent: &str, child: &str) -> Result<String, SvnError> {
    let parent = normalize_repository_path(parent)?;
    let child = normalize_repository_path(child)?;
    if parent == "/" {
        Ok(child)
    } else {
        normalize_repository_path(&format!("{parent}{child}"))
    }
}

fn relative_repository_path(path: &str) -> Result<PathBuf, SvnError> {
    let normalized = normalize_repository_path(path)?;
    if normalized == "/" {
        return Err(SvnError::InvalidArguments(
            "目录不能作为文件导出".to_string(),
        ));
    }
    let mut relative = PathBuf::new();
    for segment in normalized.trim_start_matches('/').split('/') {
        if segment.contains('\0') || segment == "." || segment == ".." {
            return Err(SvnError::InvalidArguments(format!(
                "无效的导出路径：{path}"
            )));
        }
        let mut components = Path::new(segment).components();
        if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
            return Err(SvnError::InvalidArguments(format!(
                "无效的导出路径：{path}"
            )));
        }
        relative.push(segment);
    }
    Ok(relative)
}

fn validate_folder_name(value: &str) -> Result<String, SvnError> {
    let name = value.trim();
    if name.is_empty() || name == "." || name == ".." {
        return Err(SvnError::InvalidArguments("文件夹名称不能为空".to_string()));
    }
    if name.chars().any(|character| {
        character.is_control()
            || matches!(
                character,
                '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*'
            )
    }) || name.ends_with('.')
        || name.ends_with(' ')
    {
        return Err(SvnError::InvalidArguments(
            "文件夹名称包含当前系统不允许的字符".to_string(),
        ));
    }
    let base = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    let reserved = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || base.strip_prefix("COM").is_some_and(|value| {
            matches!(value, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
        })
        || base.strip_prefix("LPT").is_some_and(|value| {
            matches!(value, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
        });
    if reserved {
        return Err(SvnError::InvalidArguments(
            "文件夹名称是系统保留名称".to_string(),
        ));
    }
    Ok(name.to_string())
}

fn validate_parent_directory(value: &str) -> Result<PathBuf, SvnError> {
    let parent = fs::canonicalize(value)
        .map_err(|error| SvnError::CommandFailed(format!("无法访问保存位置：{error}")))?;
    if !parent.is_dir() {
        return Err(SvnError::InvalidArguments("保存位置不是文件夹".to_string()));
    }
    Ok(parent)
}

fn append_txt(path: &Path) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(".txt");
    PathBuf::from(value)
}

#[derive(Clone, Default)]
struct PathTree {
    files: BTreeSet<PathBuf>,
    directories: BTreeSet<PathBuf>,
}

impl PathTree {
    fn unique_file(&mut self, desired: &Path) -> Result<PathBuf, SvnError> {
        for suffix in 1..10_000 {
            let candidate = if suffix == 1 {
                desired.to_path_buf()
            } else {
                numbered_record_path(desired, suffix)
            };
            if self.available(&candidate) {
                self.insert_file(&candidate);
                return Ok(candidate);
            }
        }
        Err(SvnError::CommandFailed(format!(
            "无法为导出文件分配名称：{}",
            desired.display()
        )))
    }

    fn available(&self, path: &Path) -> bool {
        if self.files.contains(path) || self.directories.contains(path) {
            return false;
        }
        path.ancestors()
            .skip(1)
            .filter(|ancestor| !ancestor.as_os_str().is_empty())
            .all(|ancestor| !self.files.contains(ancestor))
    }

    fn insert_file(&mut self, path: &Path) {
        self.files.insert(path.to_path_buf());
        for ancestor in path
            .ancestors()
            .skip(1)
            .filter(|ancestor| !ancestor.as_os_str().is_empty())
        {
            self.directories.insert(ancestor.to_path_buf());
        }
    }
}

fn numbered_record_path(path: &Path, suffix: usize) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let stem = path
        .file_stem()
        .map(|value| value.to_string_lossy())
        .unwrap_or_default();
    let extension = path
        .extension()
        .map(|value| value.to_string_lossy())
        .unwrap_or_default();
    if extension.is_empty() {
        parent.join(format!("{stem} ({suffix})"))
    } else {
        parent.join(format!("{stem} ({suffix}).{extension}"))
    }
}

fn create_temp_file(directory: &Path, label: &str) -> Result<PathBuf, SvnError> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for attempt in 0..1000 {
        let path = directory.join(format!(
            ".orcasvn-{label}-{}-{timestamp}-{attempt}",
            std::process::id()
        ));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(export_io_error(error)),
        }
    }
    Err(SvnError::CommandFailed("无法创建导出临时文件".to_string()))
}

fn normalize_record_file(path: &Path) -> Result<(), SvnError> {
    let parent = path
        .parent()
        .ok_or_else(|| SvnError::InvalidArguments("变更记录没有父目录".to_string()))?;
    let temporary = create_temp_file(parent, "normalize")?;
    normalize_line_endings(path, &temporary)?;
    fs::copy(&temporary, path).map_err(export_io_error)?;
    fs::remove_file(temporary).map_err(export_io_error)?;
    Ok(())
}

fn normalize_line_endings(source: &Path, destination: &Path) -> Result<(), SvnError> {
    let mut input = fs::File::open(source).map_err(export_io_error)?;
    let mut output = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(destination)
        .map_err(export_io_error)?;
    let newline: &[u8] = if cfg!(windows) { b"\r\n" } else { b"\n" };
    let mut buffer = [0u8; 64 * 1024];
    let mut pending_cr = false;

    loop {
        let count = input.read(&mut buffer).map_err(export_io_error)?;
        if count == 0 {
            break;
        }
        let mut normalized = Vec::with_capacity(count + 8);
        for &byte in &buffer[..count] {
            if pending_cr {
                normalized.extend_from_slice(newline);
                pending_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }
            match byte {
                b'\r' => pending_cr = true,
                b'\n' => normalized.extend_from_slice(newline),
                _ => normalized.push(byte),
            }
        }
        output.write_all(&normalized).map_err(export_io_error)?;
    }
    if pending_cr {
        output.write_all(newline).map_err(export_io_error)?;
    }
    output.flush().map_err(export_io_error)
}

fn create_staging_directory(parent: &Path) -> Result<PathBuf, SvnError> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for attempt in 0..1000 {
        let path = parent.join(format!(
            ".orcasvn-export-{}-{timestamp}-{attempt}",
            std::process::id()
        ));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(export_io_error(error)),
        }
    }
    Err(SvnError::CommandFailed("无法创建导出临时目录".to_string()))
}

fn publish_directory(
    staging: &Path,
    parent: &Path,
    folder_name: &str,
) -> Result<PathBuf, SvnError> {
    for suffix in 1..10_000 {
        let name = if suffix == 1 {
            folder_name.to_string()
        } else {
            format!("{folder_name} ({suffix})")
        };
        let destination = parent.join(name);
        match fs::create_dir(&destination) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(export_io_error(error)),
        }

        let moved = (|| -> std::io::Result<()> {
            for entry in fs::read_dir(staging)? {
                let entry = entry?;
                fs::rename(entry.path(), destination.join(entry.file_name()))?;
            }
            Ok(())
        })();
        if let Err(error) = moved {
            let _ = fs::remove_dir_all(&destination);
            return Err(export_io_error(error));
        }
        let _ = fs::remove_dir(staging);
        return Ok(destination);
    }
    Err(SvnError::CommandFailed(
        "无法为导出文件夹分配名称".to_string(),
    ))
}

struct StagingCleanup(PathBuf);

impl Drop for StagingCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn export_io_error(error: std::io::Error) -> SvnError {
    SvnError::CommandFailed(format!("写入导出文件失败：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_file_and_directory_changes_from_log() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<log>
<logentry revision="12">
<path kind="file" action="M">/项目/说明 &amp; 清单.txt</path>
<path kind="dir" action="D">/旧目录</path>
</logentry>
</log>"#;
        assert_eq!(
            parse_log_changes(xml, 12).unwrap(),
            vec![
                ChangedPath {
                    path: "/项目/说明 & 清单.txt".to_string(),
                    action: ChangeAction::Modify,
                    kind: NodeKind::File,
                },
                ChangedPath {
                    path: "/旧目录".to_string(),
                    action: ChangeAction::Delete,
                    kind: NodeKind::Directory,
                },
            ]
        );
    }

    #[test]
    fn parses_recursive_list_files_and_directories() {
        let xml = r#"<lists><list path="repo/trunk"><entry kind="file"><name>src/app.ts</name></entry><entry kind="dir"><name>src/empty/</name></entry></list></lists>"#;
        assert_eq!(
            parse_list_xml(xml).unwrap(),
            ListedTree {
                files: BTreeSet::from(["src/app.ts".to_string()]),
                directories: BTreeSet::from(["src/empty".to_string()]),
            }
        );
    }

    #[test]
    fn encodes_special_repository_path_characters() {
        assert_eq!(
            revision_url("https://example.test/repo", "/项目/a b#c@d%25.txt", 7).unwrap(),
            "https://example.test/repo/%E9%A1%B9%E7%9B%AE/a%20b%23c%40d%2525.txt@7"
        );
    }

    #[test]
    fn logs_against_the_accessible_workspace_url() {
        assert_eq!(
            revision_log_target("https://example.test/repo/project/", 12).unwrap(),
            "https://example.test/repo/project@12"
        );
    }

    #[test]
    fn records_stay_next_to_files_without_overwriting_content() {
        let changes = CollectedChanges {
            target_files: BTreeSet::from([
                "/src/app.ts".to_string(),
                "/src/app.ts.txt".to_string(),
            ]),
            ..CollectedChanges::default()
        };
        let plan = build_export_plan(changes).unwrap();
        assert_eq!(plan.files[0].content_path, PathBuf::from("app.ts"));
        assert_eq!(plan.files[0].record_path, PathBuf::from("app.ts (2).txt"));
        assert_eq!(plan.files[1].content_path, PathBuf::from("app.ts.txt"));
        assert_eq!(plan.files[1].record_path, PathBuf::from("app.ts.txt.txt"));
    }

    #[test]
    fn duplicate_basenames_are_flattened_without_overwriting() {
        let changes = CollectedChanges {
            target_files: BTreeSet::from([
                "/a/readme.txt".to_string(),
                "/b/readme.txt".to_string(),
            ]),
            ..CollectedChanges::default()
        };
        let plan = build_export_plan(changes).unwrap();
        let names: BTreeSet<_> = plan
            .files
            .iter()
            .map(|file| file.content_path.clone())
            .collect();
        assert_eq!(
            names,
            BTreeSet::from([PathBuf::from("readme.txt"), PathBuf::from("readme (2).txt"),])
        );
    }

    #[test]
    fn deleted_records_share_the_flat_file_namespace() {
        let changes = CollectedChanges {
            target_files: BTreeSet::from(["/src/readme.txt".to_string()]),
            previous_files: BTreeSet::from(["/old/readme.txt".to_string()]),
            ..CollectedChanges::default()
        };
        let plan = build_export_plan(changes).unwrap();
        assert_eq!(plan.files[0].content_path, PathBuf::from("readme.txt"));
        assert_eq!(plan.files[0].record_path, PathBuf::from("readme.txt.txt"));
        assert_eq!(
            plan.deleted_files[0].record_path,
            PathBuf::from("readme.txt (2).txt")
        );
    }

    #[test]
    fn directory_record_avoids_flat_file_name_collisions() {
        let changes = CollectedChanges {
            target_files: BTreeSet::from(["/目录变更.txt".to_string()]),
            target_directories: BTreeSet::from(["/empty".to_string()]),
            ..CollectedChanges::default()
        };
        let plan = build_export_plan(changes).unwrap();
        assert_eq!(
            plan.directory_record.as_deref(),
            Some(Path::new("目录变更 (2).txt"))
        );
    }

    #[test]
    fn folder_names_cannot_escape_or_use_reserved_windows_names() {
        assert_eq!(
            validate_folder_name("  r12_详细变更记录  ").unwrap(),
            "r12_详细变更记录"
        );
        for invalid in ["", "../escape", "a/b", "CON", "com1.txt", "bad."] {
            assert!(validate_folder_name(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn publishing_uses_the_next_free_name_and_keeps_existing_content() {
        let parent = std::env::temp_dir().join(format!(
            "orcasvn-export-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(parent.join("r5_详细变更记录")).unwrap();
        fs::write(parent.join("r5_详细变更记录").join("keep.txt"), "keep").unwrap();
        let staging = create_staging_directory(&parent).unwrap();
        fs::write(staging.join("new.txt"), "new").unwrap();

        let destination = publish_directory(&staging, &parent, "r5_详细变更记录").unwrap();
        assert_eq!(
            destination.file_name().unwrap().to_string_lossy(),
            "r5_详细变更记录 (2)"
        );
        assert_eq!(
            fs::read_to_string(parent.join("r5_详细变更记录").join("keep.txt")).unwrap(),
            "keep"
        );
        assert_eq!(
            fs::read_to_string(destination.join("new.txt")).unwrap(),
            "new"
        );
        let _ = fs::remove_dir_all(parent);
    }

    #[test]
    fn normalizes_mixed_line_endings_without_reencoding() {
        let directory = std::env::temp_dir().join(format!(
            "orcasvn-normalize-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&directory).unwrap();
        let source = directory.join("source");
        let destination = directory.join("destination");
        fs::write(&source, b"one\r\ntwo\nthree\rfour\xff").unwrap();
        fs::write(&destination, []).unwrap();

        normalize_line_endings(&source, &destination).unwrap();

        let expected = if cfg!(windows) {
            b"one\r\ntwo\r\nthree\r\nfour\xff".as_slice()
        } else {
            b"one\ntwo\nthree\nfour\xff".as_slice()
        };
        assert_eq!(fs::read(&destination).unwrap().as_slice(), expected);
        let _ = fs::remove_dir_all(directory);
    }

    #[cfg(unix)]
    #[test]
    fn exports_snapshot_records_without_updating_working_copy() {
        use std::process::Command;

        if !Command::new("svn")
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
            || !Command::new("svnadmin")
                .arg("--version")
                .output()
                .is_ok_and(|output| output.status.success())
        {
            return;
        }

        let root = std::env::temp_dir().join(format!(
            "orcasvn-export-integration-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        fs::create_dir_all(&root).unwrap();
        let _cleanup = Cleanup(root.clone());

        let run = |program: &str, args: &[&str], cwd: &Path| {
            let output = Command::new(program)
                .args(args)
                .env(
                    "LC_ALL",
                    if cfg!(target_os = "macos") {
                        "en_US.UTF-8"
                    } else {
                        "C.UTF-8"
                    },
                )
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{program} {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).into_owned()
        };

        let repository = root.join("repo");
        run("svnadmin", &["create", repository.to_str().unwrap()], &root);
        let repository_url = format!("file://{}", repository.to_string_lossy());
        let working_copy = root.join("wc");
        run(
            "svn",
            &["checkout", &repository_url, working_copy.to_str().unwrap()],
            &root,
        );

        fs::create_dir_all(working_copy.join("src")).unwrap();
        fs::create_dir_all(working_copy.join("empty")).unwrap();
        fs::create_dir_all(working_copy.join("old-dir")).unwrap();
        fs::write(working_copy.join("src/keep.txt"), "base\n").unwrap();
        fs::write(working_copy.join("gone.txt"), "delete\n").unwrap();
        fs::write(working_copy.join("old-dir/inside.txt"), "inside\n").unwrap();
        fs::write(working_copy.join("bin.dat"), [0xff, 0x00, 0x01]).unwrap();
        run(
            "svn",
            &["add", "src", "empty", "old-dir", "gone.txt", "bin.dat"],
            &working_copy,
        );
        run("svn", &["commit", "-m", "base"], &working_copy);

        run("svn", &["copy", "src", "copied"], &working_copy);
        fs::write(working_copy.join("src/keep.txt"), "changed\n").unwrap();
        fs::write(working_copy.join("bin.dat"), [0xfe, 0x00, 0x02]).unwrap();
        run("svn", &["delete", "gone.txt"], &working_copy);
        run("svn", &["delete", "old-dir"], &working_copy);
        run("svn", &["propset", "demo", "value", "empty"], &working_copy);
        fs::create_dir(working_copy.join("new-empty")).unwrap();
        run("svn", &["add", "new-empty"], &working_copy);
        run("svn", &["commit", "-m", "second"], &working_copy);

        let revision_before = run(
            "svn",
            &[
                "info",
                "--show-item",
                "revision",
                working_copy.to_str().unwrap(),
            ],
            &root,
        );
        let status_before = run(
            "svn",
            &["status", "--xml", working_copy.to_str().unwrap()],
            &root,
        );
        let parent = root.join("exports");
        fs::create_dir_all(parent.join("r2")).unwrap();
        fs::write(parent.join("r2").join("keep.txt"), "existing").unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let exported = runtime
            .block_on(export_revision(
                working_copy.to_str().unwrap(),
                2,
                parent.to_str().unwrap(),
                "r2",
            ))
            .unwrap();
        let exported = PathBuf::from(exported);

        assert_eq!(exported.file_name().unwrap().to_string_lossy(), "r2 (2)");
        assert!(fs::read_dir(&exported).unwrap().all(|entry| entry
            .unwrap()
            .file_type()
            .unwrap()
            .is_file()));
        assert_eq!(
            fs::read(exported.join("keep (2).txt")).unwrap().as_slice(),
            b"changed\n"
        );
        assert!(fs::read_to_string(exported.join("keep (2).txt.txt"))
            .unwrap()
            .contains("changed"));
        assert_eq!(
            fs::read(exported.join("keep.txt")).unwrap().as_slice(),
            b"base\n"
        );
        let copied_record = fs::read_to_string(exported.join("keep.txt.txt")).unwrap();
        assert!(copied_record.contains("nonexistent"));
        assert!(copied_record.contains("+base"));
        assert!(!exported.join("gone.txt").exists());
        assert!(fs::read_to_string(exported.join("gone.txt.txt"))
            .unwrap()
            .contains("-delete"));
        assert!(!exported.join("inside.txt").exists());
        assert!(fs::read_to_string(exported.join("inside.txt.txt"))
            .unwrap()
            .contains("-inside"));
        assert_eq!(
            fs::read(exported.join("bin.dat")).unwrap().as_slice(),
            &[0xfe, 0x00, 0x02]
        );
        assert!(fs::read_to_string(exported.join("bin.dat.txt"))
            .unwrap()
            .contains("bin.dat"));
        let directory_record = fs::read_to_string(exported.join("目录变更.txt")).unwrap();
        assert!(directory_record.contains("new-empty"));
        assert!(directory_record.contains("demo"));

        let revision_after = run(
            "svn",
            &[
                "info",
                "--show-item",
                "revision",
                working_copy.to_str().unwrap(),
            ],
            &root,
        );
        let status_after = run(
            "svn",
            &["status", "--xml", working_copy.to_str().unwrap()],
            &root,
        );
        assert_eq!(revision_after, revision_before);
        assert_eq!(status_after, status_before);
        assert_eq!(
            fs::read_to_string(parent.join("r2/keep.txt")).unwrap(),
            "existing"
        );
    }
}
