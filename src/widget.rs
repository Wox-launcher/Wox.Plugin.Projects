use crate::{
    ensure_github_icons_loaded, format_relative_time, get_action_labels, load_or_refresh_projects,
    now_unix_ms, state, translate, ActionLabels, GitProject, GitProvider, GithubIconCache,
};
use wox_plugin::{
    Context, GetWidgetSnapshotsOption, GetWidgetSnapshotsResult, OpenFolderOption, PluginResult,
    RunWidgetActionOption, RunWidgetActionResult, WidgetAction, WidgetEmptyState, WidgetItem,
    WidgetReason, WidgetSnapshot, WoxApi,
};

pub const RECENT_PROJECTS_WIDGET_ID: &str = "recent-projects";
const MAX_ITEMS: usize = 12;

fn project_icon_str(project: &GitProject, icon_cache: &GithubIconCache) -> String {
    if let Some(plugin_icon) = &project.wox_plugin_icon {
        return plugin_icon.clone();
    }
    if project.provider == Some(GitProvider::GitHub) {
        if let Some(url) = &project.project_url {
            if let Some(Some(avatar_url)) = icon_cache.icons.get(url) {
                return format!("url:{avatar_url}");
            }
        }
        return "relative:images/github.svg".to_string();
    }
    if project.provider == Some(GitProvider::GitLab) {
        return "relative:images/gitlab.svg".to_string();
    }
    "relative:images/app.svg".to_string()
}

fn parent_label(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches(['/', '\\']);
    let idx = trimmed.rfind(['/', '\\'])?;
    let parent = trimmed[..idx].trim_end_matches(['/', '\\']);
    if parent.is_empty() {
        return None;
    }
    let folder = parent
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(parent);
    Some(folder.to_string())
}

fn normalize_editor(raw: Option<&str>) -> &str {
    match raw.map(str::trim) {
        Some("cursor") => "cursor",
        Some("windsurf") => "windsurf",
        Some("zed") => "zed",
        Some("antigravity") => "antigravity",
        Some("file_manager") => "file_manager",
        _ => "vscode",
    }
}

fn build_projects_card(
    projects: &[GitProject],
    icon_cache: &GithubIconCache,
    labels: &ActionLabels,
    now_ms: i64,
    open_label: &str,
) -> WidgetSnapshot {
    let mut sorted: Vec<&GitProject> = projects.iter().collect();
    sorted.sort_by(|a, b| {
        b.last_commit_timestamp_ms
            .unwrap_or(0)
            .cmp(&a.last_commit_timestamp_ms.unwrap_or(0))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    let mut items = Vec::new();
    let mut actions = Vec::new();
    for project in sorted.into_iter().take(MAX_ITEMS) {
        if project.name.is_empty() || project.path.is_empty() {
            continue;
        }
        let action_id = format!("open/{}", project.path);
        let accessory = project
            .last_commit_timestamp_ms
            .map(|ts| format_relative_time(ts, now_ms, labels));
        items.push(WidgetItem {
            id: project.path.clone(),
            title: project.name.clone(),
            subtitle: parent_label(&project.path),
            accessory,
            icon: Some(project_icon_str(project, icon_cache)),
            action_id: Some(action_id.clone()),
            ..Default::default()
        });
        actions.push(WidgetAction {
            id: action_id,
            title: open_label.replace("{title}", &project.name),
            toolbar_title: Some("i18n:widget_action_open".into()),
            search_aliases: Some(vec![format!("Open {}", project.name)]),
        });
    }

    WidgetSnapshot {
        items: Some(items),
        actions: Some(actions),
        card_action_ids: Some(vec![]),
        empty_state: Some(WidgetEmptyState {
            title: "i18n:widget_empty_title".into(),
            subtitle: Some("i18n:widget_empty_subtitle".into()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub(crate) fn snapshots(
    ctx: &Context,
    api: &WoxApi,
    option: GetWidgetSnapshotsOption,
) -> PluginResult<GetWidgetSnapshotsResult> {
    let manual = option.refresh_reason() == Some(WidgetReason::Manual);
    let requests: Vec<_> = option
        .instances
        .into_iter()
        .filter(|r| r.widget_id == RECENT_PROJECTS_WIDGET_ID)
        .collect();
    if requests.is_empty() {
        return Ok(GetWidgetSnapshotsResult::default());
    }

    if manual {
        if let Ok(mut guard) = state().lock() {
            guard.index_cache = None;
        }
    }
    let projects = load_or_refresh_projects(ctx, api);
    let icon_cache = ensure_github_icons_loaded(ctx, api);
    let labels = get_action_labels(ctx, api);
    let open_label = {
        let val = translate(ctx, api, "widget_open_project");
        if val == "widget_open_project" {
            "Open {title}".to_string()
        } else {
            val
        }
    };
    let card = build_projects_card(&projects, &icon_cache, &labels, now_unix_ms(), &open_label);

    Ok(GetWidgetSnapshotsResult {
        snapshots: requests
            .into_iter()
            .map(|req| WidgetSnapshot {
                instance_id: req.instance_id,
                ..card.clone()
            })
            .collect(),
    })
}

pub(crate) fn widget_action(
    ctx: &Context,
    api: &WoxApi,
    option: RunWidgetActionOption,
) -> PluginResult<RunWidgetActionResult> {
    if option.widget_id != RECENT_PROJECTS_WIDGET_ID {
        return Ok(RunWidgetActionResult { success: false });
    }
    let Some(path) = option.action_id.strip_prefix("open/") else {
        return Ok(RunWidgetActionResult { success: false });
    };
    if path.is_empty() {
        return Ok(RunWidgetActionResult { success: false });
    }

    let projects = load_or_refresh_projects(ctx, api);
    if !projects.iter().any(|p| p.path == path) {
        return Ok(RunWidgetActionResult { success: false });
    }

    let editor = normalize_editor(option.settings.get("editor").map(String::as_str));
    let open_opt = if editor == "file_manager" {
        OpenFolderOption::new(path)
    } else {
        OpenFolderOption::with_app(path, editor)
    };
    let res = api.open_folder(ctx, open_opt);
    Ok(RunWidgetActionResult {
        success: res.success,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_labels() -> ActionLabels {
        ActionLabels {
            open_in_vscode: "Open in VSCode".into(),
            copy_path: "Copy Path".into(),
            open_in_file_manager: "Open in File Manager".into(),
            open_in_github: "Open GitHub".into(),
            open_in_gitlab: "Open GitLab".into(),
            just_now: "just now".into(),
            minutes_ago: "%d min ago".into(),
            hours_ago: "%d hr ago".into(),
            days_ago: "%d day ago".into(),
        }
    }

    #[test]
    fn sorts_projects_by_last_commit_and_caps_to_twelve() {
        let now = 1_700_000_000_000;
        let projects: Vec<GitProject> = (0..15)
            .map(|i| GitProject {
                name: format!("repo-{i:02}"),
                path: format!("/Users/dev/Projects/repo-{i:02}"),
                last_commit_timestamp_ms: Some(now - (15 - i as i64) * 60_000),
                provider: Some(GitProvider::GitHub),
                project_url: Some(format!("https://github.com/org/repo-{i:02}")),
                wox_plugin_icon: None,
            })
            .collect();
        let card = build_projects_card(
            &projects,
            &GithubIconCache::default(),
            &test_labels(),
            now,
            "Open {title}",
        );
        let items = card.items.unwrap();
        let actions = card.actions.unwrap();
        assert_eq!(items.len(), MAX_ITEMS);
        assert_eq!(items[0].title, "repo-14");
        assert_eq!(items[0].subtitle.as_deref(), Some("Projects"));
        assert_eq!(items[0].accessory.as_deref(), Some("1 min ago"));
        for item in &items {
            assert!(actions
                .iter()
                .any(|a| Some(&a.id) == item.action_id.as_ref()));
        }
    }

    #[test]
    fn normalizes_supported_editor_options() {
        assert_eq!(normalize_editor(None), "vscode");
        assert_eq!(normalize_editor(Some("cursor")), "cursor");
        assert_eq!(normalize_editor(Some("file_manager")), "file_manager");
        assert_eq!(normalize_editor(Some("unknown")), "vscode");
    }
}
