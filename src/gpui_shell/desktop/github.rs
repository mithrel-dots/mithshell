//! Public GitHub activity comes from REST. The contributions calendar uses
//! GraphQL with an explicit token or the existing GitHub CLI login.

use std::{process::Stdio, time::Duration};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::http;

use crate::gpui_shell::desktop_widgets::{GitHubActivity, GitHubSnapshot};

const API: &str = "https://api.github.com";
const AGENT_NAME: &str = "mithshell";
const CALENDAR_QUERY: &str = "query($login: String!) { user(login: $login) { contributionsCollection { contributionCalendar { totalContributions weeks { contributionDays { weekday contributionCount } } } } } }";

pub(super) struct Refresh {
    snapshot: GitHubSnapshot,
    activity_failed: bool,
    calendar_failed: bool,
}

impl Refresh {
    pub(super) fn complete(&self) -> bool {
        !self.activity_failed && !self.calendar_failed
    }

    pub(super) fn apply(mut self, previous: Option<GitHubSnapshot>) -> GitHubSnapshot {
        if let Some(previous) = previous
            && !self.complete()
        {
            if self.activity_failed && !previous.activity.is_empty() {
                self.snapshot.activity = previous.activity;
            }
            if self.calendar_failed {
                self.snapshot.weeks = previous.weeks;
                self.snapshot.total_contributions = previous.total_contributions;
            }
            self.snapshot.fetched_at = previous.fetched_at;
        }
        self.snapshot
    }
}

pub(super) fn fetch(login: &str) -> Result<Refresh> {
    let login = login.trim();
    ensure!(
        !login.is_empty()
            && login.len() <= 39
            && login
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-'),
        "invalid GitHub login"
    );
    let url = format!("{API}/users/{login}");
    let profile: Profile = rest(&url)?;
    let commits = recent_commits(login)
        .inspect_err(|_| log::debug!("desktop GitHub public commit search failed"));
    let mut activity_failed = commits.is_err();
    let mut activity = commits.unwrap_or_default();
    if activity.is_empty() {
        let events = rest::<Vec<Event>>(&format!("{url}/events/public?per_page=10"))
            .inspect_err(|_| log::debug!("desktop GitHub public events request failed"));
        activity_failed |= events.is_err();
        activity = events
            .unwrap_or_default()
            .into_iter()
            .filter_map(Event::activity)
            .collect();
    }
    let calendar =
        calendar(login).inspect_err(|_| log::debug!("desktop GitHub contributions request failed"));
    let calendar_failed = calendar.is_err();
    let calendar = calendar.ok();
    Ok(Refresh {
        activity_failed,
        calendar_failed,
        snapshot: GitHubSnapshot {
            login: profile.login,
            public_repos: profile.public_repos,
            followers: profile.followers,
            activity,
            fetched_at: if activity_failed || calendar_failed {
                None
            } else {
                glib::DateTime::now_local().ok()
            },
            total_contributions: calendar
                .as_ref()
                .map(|calendar| calendar.total_contributions),
            weeks: calendar.map_or_else(Vec::new, Calendar::weeks),
        },
    })
}

fn rest<T: serde::de::DeserializeOwned>(url: &str) -> Result<T> {
    let response = http::agent()
        .get(url)
        .header("User-Agent", AGENT_NAME)
        .header("Accept", "application/vnd.github+json")
        .call()?
        .body_mut()
        .read_to_string()?;
    Ok(serde_json::from_str(&response)?)
}

fn recent_commits(login: &str) -> Result<Vec<GitHubActivity>> {
    let url = format!(
        "{API}/search/commits?q=author%3A{login}+is%3Apublic&sort=committer-date&order=desc&per_page=10"
    );
    let response: CommitSearch = rest(&url)?;
    let mut commits: Vec<_> = response
        .items
        .into_iter()
        .filter_map(CommitHit::activity)
        .collect();
    commits.sort_by(|left, right| right.occurred_at.cmp(&left.occurred_at));
    Ok(commits)
}

#[derive(Deserialize)]
struct CommitSearch {
    items: Vec<CommitHit>,
}

#[derive(Deserialize)]
struct CommitHit {
    repository: CommitRepository,
    commit: CommitDetails,
}

#[derive(Deserialize)]
struct CommitRepository {
    full_name: String,
    private: bool,
}

#[derive(Deserialize)]
struct CommitDetails {
    message: String,
    committer: Committer,
}

#[derive(Deserialize)]
struct Committer {
    date: String,
}

impl CommitHit {
    fn activity(self) -> Option<GitHubActivity> {
        if self.repository.private {
            return None;
        }
        let subject = self.commit.message.lines().next()?.trim();
        if subject.is_empty() {
            return None;
        }
        Some(GitHubActivity {
            repository: self.repository.full_name,
            description: subject.into(),
            occurred_at: activity_time(&self.commit.committer.date)?,
        })
    }
}

fn activity_time(timestamp: &str) -> Option<glib::DateTime> {
    glib::DateTime::from_iso8601(timestamp, None)
        .ok()?
        .to_local()
        .ok()
}

#[derive(Deserialize)]
struct Profile {
    login: String,
    public_repos: u64,
    followers: u64,
}

#[derive(Deserialize)]
struct Event {
    #[serde(rename = "type")]
    kind: String,
    repo: Repository,
    payload: EventPayload,
    created_at: String,
}

#[derive(Deserialize)]
struct Repository {
    name: String,
}

#[derive(Deserialize)]
struct EventPayload {
    action: Option<String>,
}

impl Event {
    fn activity(self) -> Option<GitHubActivity> {
        let description = match self.kind.as_str() {
            "PushEvent" => "Pushed commits",
            "PullRequestEvent" if self.payload.action.as_deref() == Some("opened") => {
                "Opened a pull request"
            }
            "PullRequestEvent" => "Updated a pull request",
            "PullRequestReviewEvent" => "Reviewed a pull request",
            "PullRequestReviewCommentEvent" => "Commented on a review",
            "IssuesEvent" if self.payload.action.as_deref() == Some("opened") => "Opened an issue",
            "IssuesEvent" => "Updated an issue",
            "IssueCommentEvent" => "Commented on an issue or pull request",
            "CreateEvent" => "Created a branch, tag or repository",
            "DeleteEvent" => "Deleted a branch or tag",
            "ForkEvent" => "Forked a repository",
            "ReleaseEvent" => "Published or updated a release",
            "WatchEvent" => "Starred a repository",
            _ => return None,
        };
        Some(GitHubActivity {
            repository: self.repo.name,
            description: description.into(),
            occurred_at: activity_time(&self.created_at)?,
        })
    }
}

fn calendar(login: &str) -> Result<Calendar> {
    let token = std::env::var("MITHSHELL_GITHUB_TOKEN").unwrap_or_default();
    let response = if token.trim().is_empty() {
        calendar_with_gh(login)?
    } else {
        calendar_with_token(login, token.trim())?
    };
    Ok(response
        .data
        .and_then(|data| data.user)
        .context("GitHub contribution calendar unavailable")?
        .contributions_collection
        .contribution_calendar)
}

fn calendar_with_gh(login: &str) -> Result<Graphql> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let output = runtime.block_on(async {
        let mut command = tokio::process::Command::new("gh");
        command
            .args(["api", "graphql", "--hostname", "github.com", "-f"])
            .arg(format!("query={CALENDAR_QUERY}"))
            .arg("-f")
            .arg(format!("login={login}"))
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_TELEMETRY", "false")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        tokio::time::timeout(Duration::from_secs(8), command.output()).await?
    })?;
    ensure!(
        output.status.success(),
        "GitHub CLI contributions request failed"
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn calendar_with_token(login: &str, token: &str) -> Result<Graphql> {
    let query = serde_json::json!({
        "query": CALENDAR_QUERY,
        "variables": { "login": login }
    });
    let text = http::agent()
        .post(format!("{API}/graphql"))
        .header("User-Agent", AGENT_NAME)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .send(query.to_string().as_bytes())?
        .body_mut()
        .read_to_string()?;
    Ok(serde_json::from_str(&text)?)
}

#[derive(Deserialize)]
struct Graphql {
    data: Option<GraphqlData>,
}

#[derive(Deserialize)]
struct GraphqlData {
    user: Option<User>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct User {
    contributions_collection: Contributions,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Contributions {
    contribution_calendar: Calendar,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Calendar {
    total_contributions: u64,
    weeks: Vec<Week>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Week {
    contribution_days: Vec<Day>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Day {
    weekday: usize,
    contribution_count: u32,
}

impl Calendar {
    fn weeks(self) -> Vec<Vec<Option<u32>>> {
        self.weeks
            .into_iter()
            .map(|week| {
                let mut days = vec![None; 7];
                for day in week.contribution_days {
                    if let Some(cell) = days.get_mut(day.weekday) {
                        *cell = Some(day.contribution_count);
                    }
                }
                days
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_refresh_retains_cached_sections_and_sync_time() {
        let at = glib::DateTime::from_unix_utc(100).unwrap();
        let cached = GitHubSnapshot {
            login: "fixture".into(),
            public_repos: 5,
            followers: 1,
            total_contributions: Some(3),
            weeks: vec![vec![Some(3)]],
            activity: vec![GitHubActivity {
                repository: "fixture/app".into(),
                description: "Release".into(),
                occurred_at: at.clone(),
            }],
            fetched_at: Some(at.clone()),
        };
        let partial = Refresh {
            activity_failed: true,
            calendar_failed: true,
            snapshot: GitHubSnapshot {
                public_repos: 6,
                activity: Vec::new(),
                total_contributions: None,
                weeks: Vec::new(),
                fetched_at: None,
                ..cached.clone()
            },
        };
        assert!(!partial.complete());
        let next = partial.apply(Some(cached));
        assert_eq!(next.fetched_at, Some(at));
        assert_eq!(next.activity[0].repository, "fixture/app");
        assert_eq!(next.weeks, [vec![Some(3)]]);
        assert_eq!(next.total_contributions, Some(3));
        assert_eq!(next.public_repos, 6);
    }

    #[test]
    fn commit_activity_uses_only_public_subjects_and_committer_time() {
        let hit = |private, message| {
            serde_json::from_value::<CommitHit>(serde_json::json!({
                "repository": {"full_name": "fixture/app", "private": private},
                "commit": {
                    "message": message,
                    "author": {"date": "2026-09-10T12:00:00Z"},
                    "committer": {"date": "2026-09-11T12:00:00Z"}
                }
            }))
            .unwrap()
        };
        let activity = hit(false, "  Fix trail labels  \r\n\r\nCommit body")
            .activity()
            .unwrap();
        assert_eq!(activity.repository, "fixture/app");
        assert_eq!(activity.description, "Fix trail labels");
        assert_eq!(
            activity.occurred_at,
            activity_time("2026-09-11T12:00:00Z").unwrap()
        );
        assert!(hit(true, "Private commit").activity().is_none());
        assert!(hit(false, "  \nBody only").activity().is_none());
    }

    #[test]
    fn calendar_preserves_the_difference_between_zero_and_unreported_days() {
        let calendar: Calendar = serde_json::from_str(
            r#"{"totalContributions":5,"weeks":[{"contributionDays":[
              {"weekday":4,"contributionCount":0},{"weekday":5,"contributionCount":5}
            ]}]}"#,
        )
        .unwrap();
        assert_eq!(
            calendar.weeks(),
            [vec![None, None, None, None, Some(0), Some(5), None]]
        );
    }
}
