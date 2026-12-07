use std::str::FromStr;

use anyhow::{Context, Result};
use octocrab::Octocrab;
use serde::Deserialize;

const SUMMARY_MARKER: &str = "<!-- pr-summarizer:summary -->";

#[allow(dead_code)]
pub struct PrInfo {
    pub head_sha: String,
    pub base_sha: String,
    pub title: String,
    pub description: String,
    pub base_branch: String,
    pub head_branch: String,
    pub author: String,
    pub changed_files: Vec<ChangedFile>,
}

#[allow(dead_code)]
pub struct ChangedFile {
    pub filename: String,
    pub status: FileStatus,
    pub additions: i32,
    pub deletions: i32,
}

#[derive(Debug)]
pub enum FileStatus {
    Added,
    Modified,
    Removed,
    Renamed,
}

impl FromStr for FileStatus {
    type Err = ();
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "added" => Ok(FileStatus::Added),
            "modified" => Ok(FileStatus::Modified),
            "removed" => Ok(FileStatus::Removed),
            "renamed" => Ok(FileStatus::Renamed),
            _ => Err(()), // Explicitly return an error for unrecognized statuses
        }
    }
}

pub fn create_github_client(token: &str) -> Result<Octocrab> {
    Octocrab::builder()
        .personal_token(token.to_string())
        .build()
        .context("Failed to build GitHub client")
}

pub async fn get_pr_info(
    client: &Octocrab,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> Result<Option<PrInfo>> {
    // Get PR details
    let pr = client
        .pulls(owner, repo)
        .get(pr_number)
        .await
        .context("Failed to get PR details")?;

    // Get PR changed files
    let files = client
        .pulls(owner, repo)
        .list_files(pr_number)
        .await
        .context("Failed to get PR files")?;

    let current_pr = client
        .pulls(owner, repo)
        .get(pr_number)
        .await
        .context("Failed to verify PR details")?;
    if current_pr.head.sha != pr.head.sha || current_pr.base.sha != pr.base.sha {
        log::info!("PR changed while collecting files; skipping outdated summary");
        return Ok(None);
    }

    // Convert to our internal model
    let changed_files = files
        .into_iter()
        .filter_map(|file| {
            // Convert `DiffEntryStatus` to `&str` for parsing
            let status_str = format!("{:?}", file.status).to_lowercase(); // Convert to lowercase if needed
            if let Ok(status) = FileStatus::from_str(&status_str) {
                Some(ChangedFile {
                    filename: file.filename,
                    status,
                    additions: file.additions as i32,
                    deletions: file.deletions as i32,
                })
            } else {
                // Use debug formatting for `file.status`
                log::warn!("Unrecognized file status: {:?}", file.status);
                None
            }
        })
        .collect();

    fn default<T: Default>() -> impl FnOnce() -> T {
        || T::default()
    }
    Ok(Some(PrInfo {
        head_sha: pr.head.sha,
        base_sha: pr.base.sha,
        title: pr.title.unwrap_or_default(),
        description: pr.body.unwrap_or_default(),
        base_branch: pr
            .base
            .repo
            .as_ref()
            .map_or_else(default::<String>(), |repo| {
                repo.owner
                    .as_ref()
                    .map_or_else(default::<String>(), |owner| owner.login.clone())
            }),
        head_branch: pr.head.ref_field,
        author: pr.user.unwrap().login,
        changed_files,
    }))
}

#[derive(Deserialize)]
struct Comment {
    id: u64,
    body: Option<String>,
}

pub async fn post_pr_comment(
    client: &Octocrab,
    owner: &str,
    repo: &str,
    pr_number: u64,
    head_sha: &str,
    base_sha: &str,
    comment: &str,
) -> Result<bool> {
    let route = format!("/repos/{owner}/{repo}/issues/{pr_number}/comments");
    let mut page = 1u32;
    let mut existing = None;
    loop {
        let comments: Vec<Comment> = client
            .get(&route, Some(&[("per_page", 100), ("page", page)]))
            .await
            .context("Failed to list PR comments")?;
        let count = comments.len();
        for item in comments {
            if item
                .body
                .as_deref()
                .is_some_and(|body| body.lines().next() == Some(SUMMARY_MARKER))
            {
                anyhow::ensure!(existing.is_none(), "Multiple PR Summarizer comments found");
                existing = Some(item.id);
            }
        }
        if count < 100 {
            break;
        }
        page += 1;
    }

    let pr: serde_json::Value = client
        .get(
            format!("/repos/{owner}/{repo}/pulls/{pr_number}"),
            None::<&()>,
        )
        .await
        .context("Failed to verify current PR head")?;
    let current_sha = pr["head"]["sha"]
        .as_str()
        .context("Current PR head SHA is missing")?;
    let current_base_sha = pr["base"]["sha"]
        .as_str()
        .context("Current PR base SHA is missing")?;
    if current_sha != head_sha || current_base_sha != base_sha {
        log::info!("Skipping summary: PR head or base changed during analysis");
        return Ok(false);
    }

    let body = format!("{SUMMARY_MARKER}\n{comment}");
    let payload = serde_json::json!({ "body": body });
    let _: serde_json::Value = match existing {
        Some(id) => client
            .patch(
                format!("/repos/{owner}/{repo}/issues/comments/{id}"),
                Some(&payload),
            )
            .await
            .context("Failed to update PR summary comment")?,
        None => client
            .post(&route, Some(&payload))
            .await
            .context("Failed to create PR summary comment")?,
    };
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct State {
        head: String,
        comments: Vec<Value>,
    }

    async fn mock_github(state: Arc<Mutex<State>>) -> (Octocrab, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                let (header_end, content_length) = loop {
                    let n = stream.read(&mut buffer).await.unwrap();
                    assert_ne!(n, 0);
                    request.extend_from_slice(&buffer[..n]);
                    if let Some(pos) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                        let header = String::from_utf8_lossy(&request[..pos]);
                        let len = header
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        break (pos + 4, len);
                    }
                };
                while request.len() < header_end + content_length {
                    let n = stream.read(&mut buffer).await.unwrap();
                    assert_ne!(n, 0);
                    request.extend_from_slice(&buffer[..n]);
                }
                let header = String::from_utf8_lossy(&request[..header_end]);
                let first = header.lines().next().unwrap();
                let body = {
                    let mut state = state.lock().unwrap();
                    if first.starts_with("GET /repos/owner/repo/pulls/1 ") {
                        json!({"head": {"sha": state.head}, "base": {"sha": "base"}})
                    } else if first.starts_with("GET /repos/owner/repo/issues/1/comments?") {
                        let page: usize = first
                            .split("page=")
                            .last()
                            .unwrap()
                            .split(|c: char| !c.is_ascii_digit())
                            .next()
                            .unwrap()
                            .parse()
                            .unwrap();
                        json!(state
                            .comments
                            .iter()
                            .skip((page - 1) * 100)
                            .take(100)
                            .collect::<Vec<_>>())
                    } else if first.starts_with("POST /repos/owner/repo/issues/1/comments ") {
                        let payload: Value =
                            serde_json::from_slice(&request[header_end..]).unwrap();
                        let comment = json!({"id": 42, "body": payload["body"]});
                        state.comments.push(comment.clone());
                        comment
                    } else if first.starts_with("PATCH /repos/owner/repo/issues/comments/42 ") {
                        let payload: Value =
                            serde_json::from_slice(&request[header_end..]).unwrap();
                        let comment = state.comments.iter_mut().find(|c| c["id"] == 42).unwrap();
                        comment["body"] = payload["body"].clone();
                        comment.clone()
                    } else {
                        panic!("Unexpected request: {first}");
                    }
                };
                let body = body.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(), body
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client = Octocrab::builder()
            .base_uri(format!("http://{address}"))
            .unwrap()
            .build()
            .unwrap();
        (client, server)
    }

    fn summary_for(sha: &str, filename: &str) -> String {
        let pr = PrInfo {
            head_sha: sha.to_string(),
            base_sha: "base".to_string(),
            title: String::new(),
            description: String::new(),
            base_branch: String::new(),
            head_branch: String::new(),
            author: String::new(),
            changed_files: vec![ChangedFile {
                filename: filename.to_string(),
                status: FileStatus::Added,
                additions: 1,
                deletions: 0,
            }],
        };
        let summary = crate::summarizer::generate_summary(&pr).unwrap();
        crate::format_comment(&pr, &summary, "joke", "owner", "repo")
    }

    #[tokio::test]
    async fn older_run_cannot_replace_newer_summary() {
        let state = Arc::new(Mutex::new(State {
            head: "commit-a".into(),
            comments: vec![json!({"id": 1, "body": "A human comment"})],
        }));
        let (client, server) = mock_github(state.clone()).await;
        let a = summary_for("commit-a", "old.rs");
        let b = summary_for("commit-b", "new.rs");

        assert!(
            post_pr_comment(&client, "owner", "repo", 1, "commit-a", "base", &a)
                .await
                .unwrap()
        );
        state.lock().unwrap().head = "commit-b".into();
        assert!(
            post_pr_comment(&client, "owner", "repo", 1, "commit-b", "base", &b)
                .await
                .unwrap()
        );
        assert!(
            !post_pr_comment(&client, "owner", "repo", 1, "commit-a", "base", &a)
                .await
                .unwrap()
        );

        let state = state.lock().unwrap();
        assert_eq!(state.comments.len(), 2);
        assert_eq!(state.comments[0]["body"], "A human comment");
        let body = state.comments[1]["body"].as_str().unwrap();
        assert!(body.contains("`commit-b`"));
        assert!(body.contains("new.rs"));
        assert!(!body.contains("commit-a"));
        assert!(!body.contains("old.rs"));
        server.abort();
    }

    #[tokio::test]
    async fn updates_summary_on_later_comment_page() {
        let mut comments: Vec<Value> = (0..100)
            .map(|id| json!({"id": id + 100, "body": "Human comment"}))
            .collect();
        comments.push(json!({"id": 42, "body": format!("{SUMMARY_MARKER}\nold")}));
        let state = Arc::new(Mutex::new(State {
            head: "commit-b".into(),
            comments,
        }));
        let (client, server) = mock_github(state.clone()).await;
        let summary = summary_for("commit-b", "new.rs");
        assert!(
            post_pr_comment(&client, "owner", "repo", 1, "commit-b", "base", &summary)
                .await
                .unwrap()
        );
        let state = state.lock().unwrap();
        assert_eq!(state.comments.len(), 101);
        assert!(state.comments[100]["body"]
            .as_str()
            .unwrap()
            .contains("new.rs"));
        server.abort();
    }
}
