use anyhow::{Context, Result};
use octocrab::models::repos::DiffEntryStatus;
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
    Copied,
    Unchanged,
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

    let changed_files = get_changed_files(client, owner, repo, pr_number).await?;

    let current_pr = client
        .pulls(owner, repo)
        .get(pr_number)
        .await
        .context("Failed to verify PR details")?;
    if current_pr.head.sha != pr.head.sha || current_pr.base.sha != pr.base.sha {
        log::info!("PR changed while collecting files; skipping outdated summary");
        return Ok(None);
    }

    if let Some(expected) = current_pr.changed_files {
        anyhow::ensure!(
            changed_files.len() as u64 == expected,
            "GitHub returned {} of {expected} changed files; refusing to publish an incomplete summary",
            changed_files.len()
        );
    }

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

async fn get_changed_files(
    client: &Octocrab,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> Result<Vec<ChangedFile>> {
    let first_page = client
        .pulls(owner, repo)
        .list_files(pr_number)
        .await
        .context("Failed to get PR files")?;
    let files = client
        .all_pages(first_page)
        .await
        .context("Failed to get all PR files")?;

    files
        .into_iter()
        .map(|file| {
            let status = match file.status {
                DiffEntryStatus::Added => FileStatus::Added,
                DiffEntryStatus::Modified => FileStatus::Modified,
                DiffEntryStatus::Removed => FileStatus::Removed,
                DiffEntryStatus::Renamed => FileStatus::Renamed,
                DiffEntryStatus::Copied => FileStatus::Copied,
                DiffEntryStatus::Changed => FileStatus::Modified,
                DiffEntryStatus::Unchanged => FileStatus::Unchanged,
                status => anyhow::bail!("Unsupported status {status:?} for {}", file.filename),
            };
            Ok(ChangedFile {
                filename: file.filename,
                status,
                additions: file.additions as i32,
                deletions: file.deletions as i32,
            })
        })
        .collect()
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
        file_pages: Vec<Vec<Value>>,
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
                let (body, extra_headers) = {
                    let mut state = state.lock().unwrap();
                    if first.starts_with("GET /repos/owner/repo/pulls/1/files") {
                        let page = if first.contains("page=2") { 1 } else { 0 };
                        let link = if page + 1 < state.file_pages.len() {
                            format!(
                                "Link: <http://{address}/repos/owner/repo/pulls/1/files?page=2>; rel=\"next\"\r\n"
                            )
                        } else {
                            String::new()
                        };
                        (json!(state.file_pages[page]), link)
                    } else if first.starts_with("GET /repos/owner/repo/pulls/1 ") {
                        (
                            json!({"head": {"sha": state.head}, "base": {"sha": "base"}}),
                            String::new(),
                        )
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
                        (
                            json!(state
                                .comments
                                .iter()
                                .skip((page - 1) * 100)
                                .take(100)
                                .collect::<Vec<_>>()),
                            String::new(),
                        )
                    } else if first.starts_with("POST /repos/owner/repo/issues/1/comments ") {
                        let payload: Value =
                            serde_json::from_slice(&request[header_end..]).unwrap();
                        let comment = json!({"id": 42, "body": payload["body"]});
                        state.comments.push(comment.clone());
                        (comment, String::new())
                    } else if first.starts_with("PATCH /repos/owner/repo/issues/comments/42 ") {
                        let payload: Value =
                            serde_json::from_slice(&request[header_end..]).unwrap();
                        let comment = state.comments.iter_mut().find(|c| c["id"] == 42).unwrap();
                        comment["body"] = payload["body"].clone();
                        (comment.clone(), String::new())
                    } else {
                        panic!("Unexpected request: {first}");
                    }
                };
                let body = body.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n{}",
                    body.len(), extra_headers, body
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
            file_pages: vec![],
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
            file_pages: vec![],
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

    fn file(filename: &str, status: &str) -> Value {
        json!({
            "sha": "abc",
            "filename": filename,
            "status": status,
            "additions": 1,
            "deletions": 0,
            "changes": 1,
            "blob_url": null,
            "raw_url": null,
            "contents_url": "https://example.com/file"
        })
    }

    #[tokio::test]
    async fn added_and_removed_files_on_later_pages_are_summarized() {
        let first = (0..30)
            .map(|index| file(&format!("existing-{index}.rs"), "modified"))
            .collect();
        let state = Arc::new(Mutex::new(State {
            head: "commit-b".into(),
            comments: vec![],
            file_pages: vec![
                first,
                vec![
                    file("test_resources/testfile.txt", "added"),
                    file("removed.txt", "removed"),
                ],
            ],
        }));
        let (client, server) = mock_github(state).await;
        let changed_files = get_changed_files(&client, "owner", "repo", 1)
            .await
            .unwrap();
        assert_eq!(changed_files.len(), 32);
        let pr = PrInfo {
            head_sha: "commit-b".into(),
            base_sha: "base".into(),
            title: "Changes".into(),
            description: "- Existing details".into(),
            base_branch: String::new(),
            head_branch: String::new(),
            author: String::new(),
            changed_files,
        };
        let summary = crate::summarizer::generate_summary(&pr).unwrap();
        assert!(summary.description.contains("Added 1 file(s)"));
        assert!(summary.description.contains("Removed 1 file(s)"));
        assert!(summary
            .affected_files
            .contains("[+] test_resources/testfile.txt"));
        assert!(summary.affected_files.contains("[-] removed.txt"));
        assert!(summary.affected_files.contains("[M] existing-0.rs"));
        server.abort();
    }
}
