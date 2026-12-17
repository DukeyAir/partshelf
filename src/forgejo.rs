//! A small client for the Forgejo / Gitea API: list and create projects.
//!
//! A project is a repository that carries the topic [`TOPIC`]. That keeps CAD
//! projects apart from the code repositories on the same server.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

/// Repositories with this topic are listed as projects.
pub const TOPIC: &str = "partshelf";

#[derive(Debug, Clone, Deserialize)]
pub struct Owner {
    pub login: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RemoteProject {
    pub name: String,
    pub full_name: String,
    pub owner: Owner,
    #[serde(default)]
    pub description: String,
    pub clone_url: String,
    #[serde(default)]
    pub ssh_url: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Deserialize)]
struct SearchReply {
    #[serde(default)]
    data: Vec<RemoteProject>,
}

pub struct Client {
    base: String,
    token: String,
    agent: ureq::Agent,
}

impl Client {
    pub fn new(base: &str, token: &str) -> Result<Self> {
        let base = base.trim().trim_end_matches('/').to_string();
        if base.is_empty() {
            bail!("no server address is set (Settings)");
        }
        if token.trim().is_empty() {
            bail!("no API token is set (Settings, or the PARTSHELF_TOKEN variable)");
        }
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build();
        Ok(Self { base, token: token.trim().to_string(), agent })
    }

    fn url(&self, path: &str) -> String {
        format!("{}/api/v1{}", self.base, path)
    }

    fn get(&self, path: &str) -> ureq::Request {
        self.agent
            .get(&self.url(path))
            .set("Authorization", &format!("token {}", self.token))
            .set("Accept", "application/json")
    }

    /// The login name the token belongs to.
    pub fn whoami(&self) -> Result<String> {
        let owner: Owner = self
            .get("/user")
            .call()
            .map_err(explain)?
            .into_json()
            .context("read the signed-in user")?;
        Ok(owner.login)
    }

    /// Every project the token can see. `owner` narrows the list when it is not empty.
    pub fn list_projects(&self, owner: &str) -> Result<Vec<RemoteProject>> {
        let mut projects = Vec::new();
        for page in 1..=20 {
            let reply: SearchReply = self
                .get("/repos/search")
                .query("q", TOPIC)
                .query("topic", "true")
                .query("limit", "50")
                .query("page", &page.to_string())
                .call()
                .map_err(explain)?
                .into_json()
                .context("read the project list")?;
            let count = reply.data.len();
            projects.extend(reply.data);
            if count < 50 {
                break;
            }
        }
        let owner = owner.trim();
        if !owner.is_empty() {
            projects.retain(|p| p.owner.login.eq_ignore_ascii_case(owner));
        }
        projects.sort_by_key(|a| a.name.to_lowercase());
        Ok(projects)
    }

    /// Creates an empty private repository and marks it as a project.
    pub fn create_project(&self, owner: &str, name: &str, description: &str) -> Result<RemoteProject> {
        let me = self.whoami()?;
        let owner = owner.trim();
        let path = if owner.is_empty() || owner.eq_ignore_ascii_case(&me) {
            "/user/repos".to_string()
        } else {
            format!("/orgs/{owner}/repos")
        };
        let project: RemoteProject = self
            .agent
            .post(&self.url(&path))
            .set("Authorization", &format!("token {}", self.token))
            .set("Accept", "application/json")
            .send_json(serde_json::json!({
                "name": name,
                "description": description,
                "private": true,
                "auto_init": false,
                "default_branch": "main",
            }))
            .map_err(explain)?
            .into_json()
            .context("read the new project")?;
        self.agent
            .put(&self.url(&format!("/repos/{}/topics/{TOPIC}", project.full_name)))
            .set("Authorization", &format!("token {}", self.token))
            .call()
            .map_err(explain)?;
        Ok(project)
    }
}

/// Turns a transport or status error into a sentence that names the cause.
fn explain(error: ureq::Error) -> anyhow::Error {
    match error {
        ureq::Error::Status(401, _) => anyhow!("the server refused the API token (401)"),
        ureq::Error::Status(403, _) => anyhow!("the API token lacks a permission for this (403)"),
        ureq::Error::Status(404, _) => anyhow!("the server has no such address (404): check the server address and owner"),
        ureq::Error::Status(409, _) => anyhow!("a repository with this name already exists (409)"),
        ureq::Error::Status(code, reply) => {
            let body = reply.into_string().unwrap_or_default();
            anyhow!("the server answered {code}: {}", body.chars().take(200).collect::<String>())
        }
        ureq::Error::Transport(transport) => anyhow!("the server could not be reached: {transport}"),
    }
}
