mod widget;

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use wox_plugin::{
    export_wox_plugin, Context, CopyParams, GetWidgetSnapshotsOption, GetWidgetSnapshotsResult,
    HttpFetchBatchOption, HttpFetchOption, InitParams, ListDirOption, LogLevel, OpenFolderOption,
    OpenUrlOption, Query, QueryResponse, QueryResult, QueryResultRestore, QueryResultTail,
    ReadCacheOption, ReadFileOption, RestoreQueryResultRequest, RunWidgetActionOption,
    RunWidgetActionResult, StatPathOption, WoxApi, WoxImage, WoxPlugin, WriteCacheOption,
};

const PROJECTS_INDEX_CACHE_KEY: &str = "projects_index";
const GITHUB_ICONS_CACHE_KEY: &str = "github_icons";
const PROJECT_PATH_CONTEXT_KEY: &str = "projectPath";
const PROJECT_URL_CONTEXT_KEY: &str = "projectUrl";
const MAX_GITHUB_AVATAR_FETCH_PER_QUERY: usize = 8;
const GITHUB_FETCH_TIMEOUT_MS: i32 = 1500;
const GITHUB_FETCH_CONCURRENCY: i32 = 6;
const MAX_GIT_CONFIG_BYTES: usize = 64 * 1024;
const MAX_GIT_LOG_TAIL_BYTES: usize = 8192;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
struct ScanDirectory {
    dir_path: String,
    disabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum GitProvider {
    GitHub,
    GitLab,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
struct GitProject {
    name: String,
    path: String,
    last_commit_timestamp_ms: Option<i64>,
    provider: Option<GitProvider>,
    project_url: Option<String>,
    wox_plugin_icon: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CachedDirectory {
    canonical_path: String,
    mod_time_unix: i64,
    projects: Vec<GitProject>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ProjectsIndexCache {
    signature: String,
    directories: HashMap<String, CachedDirectory>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct GithubIconCache {
    icons: HashMap<String, Option<String>>,
}

#[derive(Debug, Clone)]
struct ActionLabels {
    open_in_vscode: String,
    copy_path: String,
    open_in_file_manager: String,
    open_in_github: String,
    open_in_gitlab: String,
    just_now: String,
    minutes_ago: String,
    hours_ago: String,
    days_ago: String,
}

#[derive(Default)]
struct PluginState {
    platform: String,
    index_cache: Option<ProjectsIndexCache>,
    github_icons: Option<GithubIconCache>,
}

static STATE: OnceLock<Mutex<PluginState>> = OnceLock::new();

fn state() -> &'static Mutex<PluginState> {
    STATE.get_or_init(|| Mutex::new(PluginState::default()))
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn join_host_path(base: &str, child: &str) -> String {
    let sep = if base.contains('\\') && !base.contains('/') {
        '\\'
    } else {
        '/'
    };
    let trimmed_base = base.trim_end_matches(['/', '\\']);
    let trimmed_child = child.trim_start_matches(['/', '\\']);
    let normalized_child = if sep == '\\' {
        trimmed_child.replace('/', "\\")
    } else {
        trimmed_child.replace('\\', "/")
    };
    if trimmed_base.is_empty() {
        normalized_child
    } else if normalized_child.is_empty() {
        trimmed_base.to_string()
    } else {
        format!("{}{}{}", trimmed_base, sep, normalized_child)
    }
}

fn resolve_gitdir_target(project_path: &str, raw_target: &str) -> String {
    let trimmed = raw_target.trim();
    if trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || (trimmed.len() >= 3 && trimmed.as_bytes()[1] == b':' && trimmed.as_bytes()[2] == b'\\')
        || (trimmed.len() >= 3 && trimmed.as_bytes()[1] == b':' && trimmed.as_bytes()[2] == b'/')
    {
        return trimmed.to_string();
    }
    let mut base = project_path.trim_end_matches(['/', '\\']).to_string();
    let sep = if base.contains('\\') && !base.contains('/') {
        '\\'
    } else {
        '/'
    };
    for part in trimmed.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                if let Some(pos) = base.rfind(['/', '\\']) {
                    if pos > 0 {
                        base.truncate(pos);
                    }
                }
            }
            seg => {
                base.push(sep);
                base.push_str(seg);
            }
        }
    }
    base
}

fn parse_git_pointer_file(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("gitdir:") {
            let target = rest.trim();
            if !target.is_empty() {
                return Some(target.to_string());
            }
        }
    }
    None
}

fn parse_git_config_remote_url(content: &str) -> Option<String> {
    let mut current_remote: Option<String> = None;
    let mut origin_url: Option<String> = None;
    let mut upstream_url: Option<String> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let inner = line[1..line.len() - 1].trim();
            current_remote = parse_remote_section_name(inner);
            continue;
        }
        let Some(remote_name) = current_remote.as_deref() else {
            continue;
        };
        if let Some((key, value)) = line.split_once('=') {
            if key.trim().eq_ignore_ascii_case("url") {
                let url = value.trim().trim_matches('"').to_string();
                if url.is_empty() {
                    continue;
                }
                if remote_name == "origin" && origin_url.is_none() {
                    origin_url = Some(url);
                } else if remote_name == "upstream" && upstream_url.is_none() {
                    upstream_url = Some(url);
                }
            }
        }
    }

    origin_url.or(upstream_url)
}

fn parse_remote_section_name(section: &str) -> Option<String> {
    let rest = section.strip_prefix("remote")?.trim();
    if rest.starts_with('"') && rest.ends_with('"') && rest.len() >= 2 {
        return Some(rest[1..rest.len() - 1].to_ascii_lowercase());
    }
    None
}

fn parse_project_page_url(remote_url: &str) -> Option<(GitProvider, String)> {
    let normalized = remote_url.trim().replace('\\', "/");
    let lower = normalized.to_ascii_lowercase();
    let (provider, host) = if lower.contains("github.com") {
        (GitProvider::GitHub, "github.com")
    } else if lower.contains("gitlab.com") {
        (GitProvider::GitLab, "gitlab.com")
    } else {
        return None;
    };

    let path = extract_remote_project_path(&normalized, host)?;
    Some((provider, format!("https://{}/{}", host, path)))
}

fn extract_remote_project_path(remote_url: &str, host: &str) -> Option<String> {
    let lower = remote_url.to_ascii_lowercase();
    let host_idx = lower.find(host)?;
    let after_host = &remote_url[host_idx + host.len()..];
    let raw_path = after_host
        .strip_prefix('/')
        .or_else(|| after_host.strip_prefix(':'))?;

    let mut path = raw_path.trim();
    if let Some(stripped) = path.strip_suffix(".git") {
        path = stripped;
    } else if path.len() >= 4 && path[path.len() - 4..].eq_ignore_ascii_case(".git") {
        path = &path[..path.len() - 4];
    }
    let path = path.trim_matches('/');
    if path.is_empty() {
        None
    } else {
        Some(path.to_string())
    }
}

fn parse_last_commit_timestamp_from_reflog(content: &str) -> Option<i64> {
    for raw_line in content.lines().rev() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let header = line.split('\t').next().unwrap_or(line).trim();
        let mut tokens = header.split_whitespace().rev();
        let _tz = tokens.next()?;
        let ts_token = tokens.next()?;
        if let Ok(ts_secs) = ts_token.parse::<i64>() {
            if ts_secs > 0 {
                return Some(ts_secs * 1000);
            }
        }
    }
    None
}

fn parse_wox_plugin_icon(project_path: &str, content: &str) -> Option<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct MinimalPluginManifest {
        min_wox_version: Option<String>,
        icon: Option<String>,
    }

    let manifest: MinimalPluginManifest = serde_json::from_str(content).ok()?;
    let min_ver = manifest.min_wox_version.unwrap_or_default();
    let icon = manifest.icon.unwrap_or_default();
    if min_ver.trim().is_empty() || icon.trim().is_empty() {
        return None;
    }
    if let Some(rel) = icon.strip_prefix("relative:") {
        Some(format!("absolute:{}", join_host_path(project_path, rel)))
    } else {
        Some(icon)
    }
}

fn parse_wox_image(raw: &str) -> WoxImage {
    if let Some((kind, data)) = raw.split_once(':') {
        match kind {
            "emoji" => return WoxImage::emoji(data),
            "url" => return WoxImage::url(data),
            "absolute" => return WoxImage::absolute_path(data),
            "relative" => return WoxImage::relative_path(data),
            "svg" => return WoxImage::svg(data),
            "theme" => return WoxImage::theme(data),
            _ => {}
        }
    }
    WoxImage::relative_path("images/app.svg")
}

fn format_relative_time(timestamp_ms: i64, now_ms: i64, labels: &ActionLabels) -> String {
    let diff_ms = (now_ms - timestamp_ms).max(0);
    let minutes = diff_ms / (60 * 1000);
    if minutes < 1 {
        return labels.just_now.clone();
    }
    if minutes < 60 {
        return labels.minutes_ago.replace("%d", &minutes.to_string());
    }
    let hours = minutes / 60;
    if hours < 24 {
        return labels.hours_ago.replace("%d", &hours.to_string());
    }
    let days = hours / 24;
    labels.days_ago.replace("%d", &days.to_string())
}

fn decode_html_json_string(raw: &str) -> String {
    raw.replace("\\u002F", "/")
        .replace("\\u002f", "/")
        .replace("\\u0026", "&")
        .replace("\\/", "/")
        .replace("&amp;", "&")
}

fn extract_json_field_value<'a>(haystack: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{}\":\"", key);
    let start = haystack.find(&needle)? + needle.len();
    let rest = &haystack[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn parse_github_page_icon(html: &str) -> Option<String> {
    for key in ["ownerAvatar", "ownerAvatarUrl", "avatarUrl"] {
        if let Some(raw) = extract_json_field_value(html, key) {
            let decoded = decode_html_json_string(raw);
            if decoded.starts_with("https://") || decoded.starts_with("http://") {
                return Some(decoded);
            }
        }
    }
    None
}

fn parse_scan_directories(raw: &str) -> Vec<ScanDirectory> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    serde_json::from_str::<Vec<ScanDirectory>>(raw).unwrap_or_default()
}

fn directories_signature(dirs: &[ScanDirectory]) -> String {
    serde_json::to_string(dirs).unwrap_or_default()
}

fn read_file_text(ctx: &Context, api: &WoxApi, path: &str, max_bytes: usize) -> Option<String> {
    let res = api.read_file(ctx, ReadFileOption::new(path).with_max_bytes(max_bytes));
    if res.success {
        Some(res.data)
    } else {
        None
    }
}

fn read_file_tail_text(ctx: &Context, api: &WoxApi, path: &str, tail_bytes: usize) -> Option<String> {
    let res = api.read_file(ctx, ReadFileOption::new(path).with_tail_bytes(tail_bytes));
    if res.success {
        Some(res.data)
    } else {
        None
    }
}

fn inspect_project(ctx: &Context, api: &WoxApi, project_path: &str, project_name: &str) -> Option<GitProject> {
    let dot_git_path = join_host_path(project_path, ".git");
    let dot_git_stat = api.stat_path(ctx, StatPathOption::new(&dot_git_path));
    if !dot_git_stat.success || !dot_git_stat.exists {
        return None;
    }

    let git_dir = if dot_git_stat.is_dir {
        dot_git_stat.path
    } else {
        let pointer = read_file_text(ctx, api, &dot_git_stat.path, 8192)?;
        let target = parse_git_pointer_file(&pointer)?;
        resolve_gitdir_target(project_path, &target)
    };

    let (provider, project_url) = match read_file_text(ctx, api, &join_host_path(&git_dir, "config"), MAX_GIT_CONFIG_BYTES) {
        Some(config) => match parse_git_config_remote_url(&config).and_then(|u| parse_project_page_url(&u)) {
            Some((p, u)) => (Some(p), Some(u)),
            None => (None, None),
        },
        None => (None, None),
    };

    let mut last_commit_timestamp_ms =
        read_file_tail_text(ctx, api, &join_host_path(&git_dir, "logs/HEAD"), MAX_GIT_LOG_TAIL_BYTES)
            .and_then(|logs| parse_last_commit_timestamp_from_reflog(&logs));

    if last_commit_timestamp_ms.is_none() {
        let head_path = join_host_path(&git_dir, "HEAD");
        if let Some(head_text) = read_file_text(ctx, api, &head_path, 512) {
            if let Some(ref_rel) = head_text.trim().strip_prefix("ref:") {
                let ref_stat = api.stat_path(ctx, StatPathOption::new(join_host_path(&git_dir, ref_rel.trim())));
                if ref_stat.success && ref_stat.exists && ref_stat.mod_time_unix > 0 {
                    last_commit_timestamp_ms = Some(ref_stat.mod_time_unix * 1000);
                }
            }
        }
        if last_commit_timestamp_ms.is_none() {
            let head_stat = api.stat_path(ctx, StatPathOption::new(head_path));
            if head_stat.success && head_stat.exists && head_stat.mod_time_unix > 0 {
                last_commit_timestamp_ms = Some(head_stat.mod_time_unix * 1000);
            }
        }
    }

    let plugin_json_path = join_host_path(project_path, "plugin.json");
    let plugin_json_stat = api.stat_path(ctx, StatPathOption::new(&plugin_json_path));
    let wox_plugin_icon = if plugin_json_stat.success && plugin_json_stat.exists && !plugin_json_stat.is_dir {
        read_file_text(ctx, api, &plugin_json_stat.path, MAX_GIT_CONFIG_BYTES)
            .and_then(|content| parse_wox_plugin_icon(project_path, &content))
    } else {
        None
    };

    Some(GitProject {
        name: project_name.to_string(),
        path: project_path.to_string(),
        last_commit_timestamp_ms,
        provider,
        project_url,
        wox_plugin_icon,
    })
}

fn scan_directory(ctx: &Context, api: &WoxApi, canonical_dir: &str) -> Vec<GitProject> {
    let listing = api.list_dir(ctx, ListDirOption::new(canonical_dir));
    if !listing.success {
        return Vec::new();
    }

    let mut subdirs: Vec<_> = listing
        .entries
        .into_iter()
        .filter(|e| e.is_dir && !e.name.starts_with('.'))
        .collect();
    subdirs.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

    let mut projects = Vec::new();
    for entry in subdirs {
        if let Some(proj) = inspect_project(ctx, api, &entry.path, &entry.name) {
            projects.push(proj);
        }
    }
    projects
}

fn ensure_index_cache_loaded(ctx: &Context, api: &WoxApi) -> ProjectsIndexCache {
    if let Ok(guard) = state().lock() {
        if let Some(cached) = &guard.index_cache {
            return cached.clone();
        }
    }
    let res = api.read_cache(ctx, ReadCacheOption::new(PROJECTS_INDEX_CACHE_KEY));
    let parsed = if res.success && res.found && !res.data.trim().is_empty() {
        serde_json::from_str::<ProjectsIndexCache>(&res.data).unwrap_or_default()
    } else {
        ProjectsIndexCache::default()
    };
    if let Ok(mut guard) = state().lock() {
        guard.index_cache = Some(parsed.clone());
    }
    parsed
}

fn ensure_github_icons_loaded(ctx: &Context, api: &WoxApi) -> GithubIconCache {
    if let Ok(guard) = state().lock() {
        if let Some(cached) = &guard.github_icons {
            return cached.clone();
        }
    }
    let res = api.read_cache(ctx, ReadCacheOption::new(GITHUB_ICONS_CACHE_KEY));
    let parsed = if res.success && res.found && !res.data.trim().is_empty() {
        serde_json::from_str::<GithubIconCache>(&res.data).unwrap_or_default()
    } else {
        GithubIconCache::default()
    };
    if let Ok(mut guard) = state().lock() {
        guard.github_icons = Some(parsed.clone());
    }
    parsed
}

fn load_or_refresh_projects(ctx: &Context, api: &WoxApi) -> Vec<GitProject> {
    let raw_dirs = api.get_setting(ctx, "scanDirectories");
    let directories = parse_scan_directories(&raw_dirs);
    let signature = directories_signature(&directories);

    let prev_cache = ensure_index_cache_loaded(ctx, api);
    let signature_changed = prev_cache.signature != signature;
    let mut next_cache = ProjectsIndexCache {
        signature,
        directories: HashMap::new(),
    };
    let mut cache_dirty = signature_changed;
    let mut all_projects = Vec::new();
    let mut seen_paths = HashSet::new();

    for dir in directories {
        if dir.disabled || dir.dir_path.trim().is_empty() {
            continue;
        }
        let stat = api.stat_path(ctx, StatPathOption::new(&dir.dir_path));
        if !stat.success || !stat.exists || !stat.is_dir {
            continue;
        }

        let reuse = !signature_changed
            && prev_cache
                .directories
                .get(&dir.dir_path)
                .map(|c| c.canonical_path == stat.path && c.mod_time_unix == stat.mod_time_unix)
                .unwrap_or(false);

        let entry = if reuse {
            prev_cache.directories.get(&dir.dir_path).cloned().unwrap()
        } else {
            cache_dirty = true;
            let projects = scan_directory(ctx, api, &stat.path);
            CachedDirectory {
                canonical_path: stat.path,
                mod_time_unix: stat.mod_time_unix,
                projects,
            }
        };

        for proj in &entry.projects {
            if seen_paths.insert(proj.path.clone()) {
                all_projects.push(proj.clone());
            }
        }
        next_cache.directories.insert(dir.dir_path, entry);
    }

    if cache_dirty {
        if let Ok(mut guard) = state().lock() {
            guard.index_cache = Some(next_cache.clone());
        }
        if let Ok(serialized) = serde_json::to_string(&next_cache) {
            api.write_cache(ctx, WriteCacheOption::new(PROJECTS_INDEX_CACHE_KEY, serialized));
        }
    }

    all_projects
}

fn warm_missing_github_icons(
    ctx: &Context,
    api: &WoxApi,
    projects: &[&GitProject],
    icon_cache: &mut GithubIconCache,
) {
    let mut urls_to_fetch = Vec::new();
    let mut seen = HashSet::new();
    for proj in projects {
        if proj.wox_plugin_icon.is_some() || proj.provider != Some(GitProvider::GitHub) {
            continue;
        }
        let Some(url) = proj.project_url.as_ref() else {
            continue;
        };
        if icon_cache.icons.contains_key(url) || !seen.insert(url.clone()) {
            continue;
        }
        urls_to_fetch.push(url.clone());
        if urls_to_fetch.len() >= MAX_GITHUB_AVATAR_FETCH_PER_QUERY {
            break;
        }
    }

    if urls_to_fetch.is_empty() {
        return;
    }

    let requests: Vec<HttpFetchOption> = urls_to_fetch
        .iter()
        .map(|url| {
            HttpFetchOption::new(url.clone())
                .header("Accept", "text/html,application/xhtml+xml")
                .header("User-Agent", "Wox.Plugin.Projects")
                .timeout_ms(GITHUB_FETCH_TIMEOUT_MS)
        })
        .collect();

    let batch = api.http_fetch_batch(
        ctx,
        HttpFetchBatchOption::new(requests).max_concurrency(GITHUB_FETCH_CONCURRENCY),
    );

    if batch.results.len() == urls_to_fetch.len() {
        for (url, res) in urls_to_fetch.into_iter().zip(batch.results.into_iter()) {
            let icon = if res.success && res.status_code >= 200 && res.status_code < 300 {
                parse_github_page_icon(&res.body)
            } else {
                None
            };
            icon_cache.icons.insert(url, icon);
        }
        if let Ok(mut guard) = state().lock() {
            guard.github_icons = Some(icon_cache.clone());
        }
        if let Ok(serialized) = serde_json::to_string(icon_cache) {
            api.write_cache(ctx, WriteCacheOption::new(GITHUB_ICONS_CACHE_KEY, serialized));
        }
    }
}

fn project_icon(project: &GitProject, icon_cache: &GithubIconCache) -> WoxImage {
    if let Some(plugin_icon) = &project.wox_plugin_icon {
        return parse_wox_image(plugin_icon);
    }
    if project.provider == Some(GitProvider::GitHub) {
        if let Some(url) = &project.project_url {
            if let Some(Some(avatar_url)) = icon_cache.icons.get(url) {
                return WoxImage::url(avatar_url.clone());
            }
        }
        return WoxImage::relative_path("images/github.svg");
    }
    if project.provider == Some(GitProvider::GitLab) {
        return WoxImage::relative_path("images/gitlab.svg");
    }
    WoxImage::relative_path("images/app.svg")
}

fn translate(ctx: &Context, api: &WoxApi, key: &str) -> String {
    let val = api.get_translation(ctx, key);
    if val.is_empty() {
        key.to_string()
    } else {
        val
    }
}

fn get_action_labels(ctx: &Context, api: &WoxApi) -> ActionLabels {
    ActionLabels {
        open_in_vscode: translate(ctx, api, "open_in_vscode"),
        copy_path: translate(ctx, api, "copy_path"),
        open_in_file_manager: translate(ctx, api, "open_in_file_manager"),
        open_in_github: translate(ctx, api, "open_in_github"),
        open_in_gitlab: translate(ctx, api, "open_in_gitlab"),
        just_now: translate(ctx, api, "just_now"),
        minutes_ago: translate(ctx, api, "minutes_ago"),
        hours_ago: translate(ctx, api, "hours_ago"),
        days_ago: translate(ctx, api, "days_ago"),
    }
}

fn platform_open_url_hotkey() -> &'static str {
    let is_darwin = state()
        .lock()
        .map(|g| g.platform.eq_ignore_ascii_case("darwin"))
        .unwrap_or(false);
    if is_darwin {
        "cmd+enter"
    } else {
        "ctrl+enter"
    }
}

fn build_project_result(
    ctx: &Context,
    api: &WoxApi,
    project: &GitProject,
    labels: &ActionLabels,
    icon_cache: &GithubIconCache,
    now_ms: i64,
) -> QueryResult {
    let mut context_data = HashMap::new();
    context_data.insert(PROJECT_PATH_CONTEXT_KEY.to_string(), project.path.clone());
    if let Some(url) = &project.project_url {
        context_data.insert(PROJECT_URL_CONTEXT_KEY.to_string(), url.clone());
    }

    let mut actions = vec![
        api.action_with_id(ctx, "open_in_vscode", &labels.open_in_vscode, |action_ctx, api, ac| {
            if let Some(path) = ac.context_data.get(PROJECT_PATH_CONTEXT_KEY) {
                let res = api.open_folder(&action_ctx, OpenFolderOption::with_app(path, "vscode"));
                if !res.success {
                    api.log(&action_ctx, LogLevel::Error, format!("Failed to open VSCode: {}", res.err_msg));
                }
            }
        })
        .with_icon(WoxImage::relative_path("images/vscode.svg"))
        .with_default(true)
        .with_context_data(context_data.clone()),
        api.action_with_id(ctx, "copy_path", &labels.copy_path, |action_ctx, api, ac| {
            if let Some(path) = ac.context_data.get(PROJECT_PATH_CONTEXT_KEY) {
                api.copy(&action_ctx, CopyParams::text(path));
            }
        })
        .with_icon(WoxImage::emoji("📋"))
        .with_context_data(context_data.clone()),
        api.action_with_id(
            ctx,
            "open_in_file_manager",
            &labels.open_in_file_manager,
            |action_ctx, api, ac| {
                if let Some(path) = ac.context_data.get(PROJECT_PATH_CONTEXT_KEY) {
                    let res = api.open_folder(&action_ctx, OpenFolderOption::new(path));
                    if !res.success {
                        api.log(
                            &action_ctx,
                            LogLevel::Error,
                            format!("Failed to open folder in file manager: {}", res.err_msg),
                        );
                    }
                }
            },
        )
        .with_icon(WoxImage::emoji("🗂️"))
        .with_context_data(context_data.clone()),
    ];

    if let (Some(provider), Some(_url)) = (project.provider, project.project_url.as_ref()) {
        let (action_name, icon_path) = match provider {
            GitProvider::GitHub => (&labels.open_in_github, "images/github.svg"),
            GitProvider::GitLab => (&labels.open_in_gitlab, "images/gitlab.svg"),
        };
        actions.push(
            api.action_with_id(ctx, "open_project_page", action_name, |action_ctx, api, ac| {
                if let Some(url) = ac.context_data.get(PROJECT_URL_CONTEXT_KEY) {
                    let res = api.open_url(&action_ctx, OpenUrlOption::new(url));
                    if !res.success {
                        api.log(&action_ctx, LogLevel::Error, format!("Failed to open project URL: {}", res.err_msg));
                    }
                }
            })
            .with_icon(WoxImage::relative_path(icon_path))
            .with_hotkey(platform_open_url_hotkey())
            .with_context_data(context_data),
        );
    }

    let mut tails = Vec::new();
    if let Some(ts) = project.last_commit_timestamp_ms {
        let mut tail = QueryResultTail::text(format_relative_time(ts, now_ms, labels));
        tail.id = "last-commit-at".to_string();
        tails.push(tail);
    }

    let restore_data = HashMap::from([(PROJECT_PATH_CONTEXT_KEY.to_string(), project.path.clone())]);

    QueryResult::new(&project.name)
        .with_id(&project.path)
        .with_subtitle(&project.path)
        .with_identity_key(format!("project:{}", project.path))
        .with_restore(QueryResultRestore::new().with_data(restore_data))
        .with_icon(project_icon(project, icon_cache))
        .with_tails(tails)
        .with_actions(actions)
        .with_score(project.last_commit_timestamp_ms.unwrap_or(0))
}

#[derive(Default)]
pub struct ProjectsPlugin;

impl WoxPlugin for ProjectsPlugin {
    fn init(&mut self, ctx: &Context, api: &WoxApi, params: InitParams) -> Result<(), String> {
        if let Ok(mut guard) = state().lock() {
            guard.platform = params.platform;
        }

        api.on_setting_changed(ctx, |setting_ctx, api, key, _value| {
            if key == "scanDirectories" {
                if let Ok(mut guard) = state().lock() {
                    guard.index_cache = None;
                }
                let _ = load_or_refresh_projects(setting_ctx, api);
                api.log(setting_ctx, LogLevel::Info, "scanDirectories changed, project index refreshed");
            }
        });

        Ok(())
    }

    fn restore_query_result(
        &mut self,
        ctx: &Context,
        api: &WoxApi,
        request: RestoreQueryResultRequest,
    ) -> Result<Option<QueryResult>, String> {
        let project_path = request
            .data
            .get(PROJECT_PATH_CONTEXT_KEY)
            .map(String::as_str)
            .or_else(|| request.identity_key.strip_prefix("project:"))
            .unwrap_or("")
            .trim();
        if project_path.is_empty() {
            return Ok(None);
        }
        let cached_project = ensure_index_cache_loaded(ctx, api)
            .directories
            .values()
            .flat_map(|d| d.projects.iter())
            .find(|p| p.path == project_path)
            .cloned();

        let project = match cached_project {
            Some(p) => p,
            None => {
                let name = project_path
                    .rsplit(['/', '\\'])
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(project_path);
                match inspect_project(ctx, api, project_path, name) {
                    Some(p) => p,
                    None => return Ok(None),
                }
            }
        };

        let labels = get_action_labels(ctx, api);
        let icon_cache = ensure_github_icons_loaded(ctx, api);
        Ok(Some(build_project_result(
            ctx,
            api,
            &project,
            &labels,
            &icon_cache,
            now_unix_ms(),
        )))
    }

    fn query(&mut self, ctx: &Context, api: &WoxApi, query: Query) -> Result<QueryResponse, String> {
        let projects = load_or_refresh_projects(ctx, api);
        let search = query.search.trim().to_ascii_lowercase();

        let mut matched: Vec<&GitProject> = if search.is_empty() {
            projects.iter().collect()
        } else {
            projects
                .iter()
                .filter(|p| {
                    p.name.to_ascii_lowercase().contains(&search)
                        || p.path.to_ascii_lowercase().contains(&search)
                })
                .collect()
        };

        matched.sort_by(|a, b| {
            b.last_commit_timestamp_ms
                .unwrap_or(0)
                .cmp(&a.last_commit_timestamp_ms.unwrap_or(0))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });

        let mut icon_cache = ensure_github_icons_loaded(ctx, api);
        warm_missing_github_icons(ctx, api, &matched, &mut icon_cache);

        let labels = get_action_labels(ctx, api);
        let now_ms = now_unix_ms();
        let results = matched
            .into_iter()
            .map(|p| build_project_result(ctx, api, p, &labels, &icon_cache, now_ms))
            .collect();

        Ok(QueryResponse::from_results(results))
    }

    fn get_widget_snapshots(
        &mut self,
        ctx: &Context,
        api: &WoxApi,
        option: GetWidgetSnapshotsOption,
    ) -> Result<GetWidgetSnapshotsResult, String> {
        widget::snapshots(ctx, api, option)
    }

    fn run_widget_action(
        &mut self,
        ctx: &Context,
        api: &WoxApi,
        option: RunWidgetActionOption,
    ) -> Result<RunWidgetActionResult, String> {
        widget::widget_action(ctx, api, option)
    }
}

export_wox_plugin!(ProjectsPlugin);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_git_config_origin_and_upstream_remotes() {
        let cfg = r#"
[core]
	repositoryformatversion = 0
[remote "upstream"]
	url = git@gitlab.com:group/sub/repo.git
[remote "origin"]
	url = https://github.com/Wox-launcher/Wox.Plugin.Projects.git
"#;
        let url = parse_git_config_remote_url(cfg).unwrap();
        assert_eq!(url, "https://github.com/Wox-launcher/Wox.Plugin.Projects.git");
        let (provider, page) = parse_project_page_url(&url).unwrap();
        assert_eq!(provider, GitProvider::GitHub);
        assert_eq!(page, "https://github.com/Wox-launcher/Wox.Plugin.Projects");

        let ssh_only = r#"
[remote "upstream"]
	url = git@gitlab.com:myorg/team/tool.git
"#;
        let url2 = parse_git_config_remote_url(ssh_only).unwrap();
        let (provider2, page2) = parse_project_page_url(&url2).unwrap();
        assert_eq!(provider2, GitProvider::GitLab);
        assert_eq!(page2, "https://gitlab.com/myorg/team/tool");
    }

    #[test]
    fn parses_reflog_head_timestamp() {
        let logs = concat!(
            "0000000000000000000000000000000000000000 abcdef1234567890 Alice <a@b.c> 1700000100 +0800\tcommit (initial): init\n",
            "abcdef1234567890 1234567890abcdef Alice <a@b.c> 1700000500 +0800\tcommit: fix\twith\ttabs\n\n"
        );
        assert_eq!(parse_last_commit_timestamp_from_reflog(logs), Some(1700000500 * 1000));
        assert_eq!(parse_last_commit_timestamp_from_reflog("invalid line\n"), None);
    }

    #[test]
    fn resolves_gitdir_pointer_for_worktrees() {
        let ptr = "gitdir: ../.git/worktrees/feature-a\n";
        let target = parse_git_pointer_file(ptr).unwrap();
        assert_eq!(
            resolve_gitdir_target("/Users/dev/repo-wt", &target),
            "/Users/dev/.git/worktrees/feature-a"
        );
        assert_eq!(
            resolve_gitdir_target("/Users/dev/repo-wt", "/abs/path/.git/worktrees/x"),
            "/abs/path/.git/worktrees/x"
        );
    }

    #[test]
    fn parses_wox_plugin_icon_and_github_avatar() {
        let manifest = r#"{"MinWoxVersion":"2.5.1","Icon":"relative:images/app.svg"}"#;
        assert_eq!(
            parse_wox_plugin_icon("/Users/dev/proj", manifest).as_deref(),
            Some("absolute:/Users/dev/proj/images/app.svg")
        );

        let html = r#"<script>{"ownerAvatar":"https:\/\/avatars.githubusercontent.com\/u\/123?v=4\u0026s=64"}</script>"#;
        assert_eq!(
            parse_github_page_icon(html).as_deref(),
            Some("https://avatars.githubusercontent.com/u/123?v=4&s=64")
        );
    }

    #[test]
    fn formats_relative_time_labels() {
        let labels = ActionLabels {
            open_in_vscode: String::new(),
            copy_path: String::new(),
            open_in_file_manager: String::new(),
            open_in_github: String::new(),
            open_in_gitlab: String::new(),
            just_now: "just now".to_string(),
            minutes_ago: "%d min ago".to_string(),
            hours_ago: "%d hr ago".to_string(),
            days_ago: "%d day ago".to_string(),
        };
        let now = 1_700_000_000_000;
        assert_eq!(format_relative_time(now - 20_000, now, &labels), "just now");
        assert_eq!(format_relative_time(now - 5 * 60_000, now, &labels), "5 min ago");
        assert_eq!(format_relative_time(now - 3 * 3600_000, now, &labels), "3 hr ago");
        assert_eq!(format_relative_time(now - 2 * 86_400_000, now, &labels), "2 day ago");
    }
}
