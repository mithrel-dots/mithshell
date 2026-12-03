//! GitHub's REST API supplies public profile and activity. An optional token
//! unlocks the GraphQL contributions calendar.

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::http;

use crate::gpui_shell::desktop_widgets::{GitHubActivity, GitHubSnapshot};

const API: &str = "https://api.github.com";
const AGENT_NAME: &str = "mithshell";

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
            if self.activity_failed {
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
    let activity = rest::<Vec<Event>>(&format!("{url}/events/public?per_page=10"))
        .inspect_err(|error| log::debug!("desktop GitHub activity: {error:#}"))
        .map(|events| events.into_iter().filter_map(Event::activity).collect());
    let activity_failed = activity.is_err();
    let calendar = std::env::var("MITHSHELL_GITHUB_TOKEN")
        .ok()
        .filter(|token| !token.trim().is_empty())
        .map(|token| {
            calendar(login, token.trim())
                // Avoid including unexpected response content or credentials in logs.
                .inspect_err(|_| log::debug!("desktop GitHub contributions request failed"))
        })
        .transpose();
    let calendar_failed = calendar.is_err();
    let calendar = calendar.unwrap_or_default();
    Ok(Refresh {
        activity_failed,
        calendar_failed,
        snapshot: GitHubSnapshot {
            login: profile.login,
            public_repos: profile.public_repos,
            followers: profile.followers,
            activity: activity.unwrap_or_default(),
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
            occurred_at: glib::DateTime::from_iso8601(&self.created_at, None)
                .ok()?
                .to_local()
                .ok()?,
        })
    }
}

fn calendar(login: &str, token: &str) -> Result<Calendar> {
    let query = serde_json::json!({
        "query": "query($login: String!) { user(login: $login) { contributionsCollection { contributionCalendar { totalContributions weeks { contributionDays { weekday contributionCount } } } } } }",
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
    let response: Graphql = serde_json::from_str(&text)?;
    Ok(response
        .data
        .and_then(|data| data.user)
        .context("GitHub contribution calendar unavailable")?
        .contributions_collection
        .contribution_calendar)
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
