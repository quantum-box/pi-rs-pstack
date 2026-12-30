//! Local delegation. Agent definitions are user resources, never arbitrary paths
//! supplied by the model. Each conversation owns a private journal for resume.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use pi_rs_core::CancellationToken;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{TaskArgs, session};

#[derive(Clone, Debug)]
pub(super) struct Model {
    pub provider: String,
    pub id: String,
    pub thinking: Option<String>,
}

#[derive(Clone, Default)]
struct Agent {
    name: String,
    prompt: String,
    model: Option<String>,
    tools: Option<Vec<String>>,
}

fn key(name: &str) -> String {
    name.to_ascii_lowercase().replace(['-', '_', ' '], "")
}

fn read_agent(path: &Path) -> Option<Agent> {
    let text = std::fs::read_to_string(path).ok()?.replace("\r\n", "\n");
    let (frontmatter, body) = text.strip_prefix("---\n")?.split_once("\n---")?;
    let meta: serde_yaml::Value = serde_yaml::from_str(frontmatter).ok()?;
    let name = meta.get("name")?.as_str()?.trim();
    if name.is_empty() || meta.get("description")?.as_str()?.trim().is_empty() {
        return None;
    }
    let tools = match meta.get("tools") {
        None => None,
        Some(serde_yaml::Value::String(s)) => Some(s.split(',').map(|s| s.trim().into()).collect()),
        Some(serde_yaml::Value::Sequence(list)) => Some(
            list.iter()
                .map(|v| Some(v.as_str()?.trim().into()))
                .collect::<Option<_>>()?,
        ),
        _ => return None,
    };
    Some(Agent {
        name: name.into(),
        prompt: body.trim().into(),
        model: meta
            .get("model")
            .and_then(|value| value.as_str())
            .map(str::to_owned),
        tools,
    })
}

fn pstack_root(profile: &Path) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PSTACK_HOME") {
        return PathBuf::from(path).canonicalize().ok();
    }
    let local = profile.join("pstack");
    if local.is_dir() {
        return Some(local);
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let bundled = PathBuf::from(home).join(".codex/skills/pstack/references/.upstream");
    bundled.is_dir().then_some(bundled)
}

pub fn skills() -> Option<PathBuf> {
    pstack_root(&session::profile())
        .map(|p| p.join("skills"))
        .filter(|p| p.is_dir())
}

fn agents() -> BTreeMap<String, Agent> {
    let profile = session::profile();
    let root = pstack_root(&profile);
    let mut agents = BTreeMap::new();
    for dir in root
        .iter()
        .map(|path| path.join("agents"))
        .chain([profile.join("agents")])
    {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            if path.extension().is_some_and(|s| s == "md")
                && path.is_file()
                && let Some(agent) = read_agent(&path)
            {
                agents.insert(key(&agent.name), agent);
            }
        }
    }
    agents
        .entry("generalpurpose".into())
        .or_insert_with(|| Agent {
            name: "generalPurpose".into(),
            ..Default::default()
        });

    agents
}

pub fn agent_names() -> String {
    agents()
        .values()
        .map(|a| a.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

pub(super) struct Host {
    program: PathBuf,
    workspace: PathBuf,
    agents: BTreeMap<String, Agent>,
    skills: Option<PathBuf>,
    models: BTreeSet<(String, String)>,
    tools: Vec<String>,
}

impl Host {
    pub(super) fn from_session(s: &session::Session, owner: i32) -> std::io::Result<(Self, Model)> {
        let models = session::catalog();
        let parent = s.parent_model(&models);
        let tools = s
            .tools
            .iter()
            .filter(|name| {
                matches!(
                    name.as_str(),
                    "read"
                        | "read_text"
                        | "grep"
                        | "find"
                        | "ls"
                        | "count_lines"
                        | "bash"
                        | "powershell"
                        | "write"
                        | "edit"
                )
            })
            .cloned()
            .collect();
        Ok((
            Self {
                program: session::program(owner)?,
                workspace: s.cwd.canonicalize()?,
                agents: agents(),
                skills: skills(),
                models,
                tools,
            },
            parent,
        ))
    }

    fn resolve(&self, parent: Model, requested: Option<&str>) -> (Model, Option<String>) {
        let name = requested.unwrap_or_default().trim();
        if matches!(name, "" | "inherit" | "inherit-parent" | "auto") {
            return (parent, None);
        }
        let (id, thinking) = match name.rsplit_once(':').filter(|(_, level)| {
            matches!(
                *level,
                "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
            )
        }) {
            Some((id, level)) => (id, Some(level.to_owned())),
            None => (name, None),
        };
        let same = (parent.provider.clone(), id.to_owned());
        let qualified = id
            .split_once('/')
            .map(|(p, m)| (p.to_owned(), m.to_owned()));
        let known = |pair: &(String, String)| {
            (pair.0 == parent.provider && pair.1 == parent.id) || self.models.contains(pair)
        };
        if let Some((provider, id)) = qualified
            .filter(known)
            .or_else(|| known(&same).then_some(same))
        {
            return (
                Model {
                    provider,
                    id,
                    thinking,
                },
                None,
            );
        }
        (
            parent,
            Some(format!(
                "Requested model {name:?} is unavailable. Inherited the parent model."
            )),
        )
    }

    pub(super) fn prepare(
        &self,
        parent: Model,
        args: &TaskArgs,
        previous: Option<&Child>,
    ) -> Result<Child, String> {
        if args.environment.as_deref().is_some_and(|s| s != "local") {
            return Err("Task supports local execution only.".into());
        }
        let name = args
            .subagent_type
            .as_deref()
            .or_else(|| previous.map(|c| c.agent.as_str()))
            .unwrap_or("generalPurpose");
        let agent = self
            .agents
            .get(&key(name))
            .ok_or_else(|| format!("Unknown agent {name:?}. Available: {}", agent_names()))?;
        let cwd = match &args.cwd {
            Some(path) => self
                .workspace
                .join(path)
                .canonicalize()
                .map_err(|error| format!("Invalid Task cwd: {error}"))?,
            None => previous.map_or_else(|| self.workspace.clone(), |c| c.cwd.clone()),
        };
        if !cwd.is_dir() || !cwd.starts_with(&self.workspace) {
            return Err("Task cwd must be a directory inside this workspace.".into());
        }
        if let Some(previous) = previous
            && (previous.cwd != cwd || previous.agent != agent.name)
        {
            return Err("A resumed Task keeps its original agent and working directory.".into());
        }
        let readonly = args.readonly.unwrap_or_default()
            || previous.is_some_and(|c| c.readonly)
            || key(name) == "commentsicko";
        let (model, note) = if args.model.is_none()
            && let Some(previous) = previous
        {
            (previous.model.clone(), None)
        } else {
            self.resolve(parent, args.model.as_deref().or(agent.model.as_deref()))
        };
        let dir = match previous {
            Some(child) => child.dir.clone(),
            None => {
                let mut builder = tempfile::Builder::new();
                builder.prefix("pi-pstack-");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    builder.permissions(std::fs::Permissions::from_mode(0o700));
                }
                Arc::new(builder.tempdir().map_err(|error| error.to_string())?)
            }
        };
        if model.id.trim().is_empty() {
            return Err("The active model is unknown. Select a model in Pi first.".into());
        }
        let mut arguments: Vec<String> = [
            "--print",
            "--offline",
            "--no-trust",
            "--no-mcp",
            "--no-extensions",
            "--no-skills",
            "--no-prompt-templates",
            "--no-context-files",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        if !model.provider.is_empty() {
            arguments.extend(["--provider".into(), model.provider.clone()]);
        }
        arguments.extend([
            "--session".into(),
            dir.path()
                .join("session.jsonl")
                .to_string_lossy()
                .into_owned(),
            "--model".into(),
            model.id.clone(),
        ]);
        if let Some(thinking) = &model.thinking {
            arguments.extend(["--thinking".into(), thinking.clone()]);
        }
        let tools = self
            .tools
            .iter()
            .filter(|tool| {
                !readonly
                    || matches!(
                        tool.as_str(),
                        "read" | "read_text" | "grep" | "find" | "ls" | "count_lines"
                    )
            })
            .filter(|tool| {
                agent
                    .tools
                    .as_ref()
                    .is_none_or(|tools| tools.contains(tool))
            })
            .cloned()
            .collect::<Vec<_>>();
        if tools.is_empty() {
            arguments.push("--no-tools".into());
        } else {
            arguments.extend(["--tools".into(), tools.join(",")]);
        }
        if !agent.prompt.is_empty() {
            let mut body = agent.prompt.clone();
            if key(name) == "potetoagent"
                && let Some(skills) = &self.skills
            {
                let mode = skills.join("poteto-mode/SKILL.md");
                if mode.is_file() {
                    body.push_str(&format!(
                        "\n\nThe poteto-mode skill is at {}.",
                        mode.display()
                    ));
                }
            }
            let path = dir.path().join("agent.md");
            std::fs::write(&path, body).map_err(|error| error.to_string())?;
            arguments.extend([
                "--append-system-prompt".into(),
                path.to_string_lossy().into_owned(),
            ]);
        }
        Ok(Child {
            program: self.program.clone(),
            dir,
            cwd,
            agent: agent.name.clone(),
            readonly,
            model,
            note,
            arguments,
        })
    }
}

pub(super) struct Child {
    program: PathBuf,
    dir: Arc<tempfile::TempDir>,
    cwd: PathBuf,
    agent: String,
    readonly: bool,
    model: Model,
    note: Option<String>,
    arguments: Vec<String>,
}

impl Child {
    pub(super) fn summary(&self) -> String {
        let mut text = format!(
            "agent: {}\nmodel: {}",
            self.agent,
            if self.model.provider.is_empty() {
                self.model.id.clone()
            } else {
                format!("{}/{}", self.model.provider, self.model.id)
            }
        );
        if let Some(note) = &self.note {
            text.push_str(&format!("\nnote: {note}"));
        }
        text
    }

    pub(super) async fn run(
        &self,
        prompt: &str,
        stop: CancellationToken,
    ) -> Result<String, String> {
        if self.cwd.canonicalize().as_ref().ok() != Some(&self.cwd) {
            return Err("Task directory changed before launch.".into());
        }
        let mut process = tokio::process::Command::new(&self.program)
            .args(&self.arguments)
            .env_remove("PI_SESSION_FILE")
            .env_remove("PI_RS_MODEL_TOKEN")
            .env_remove("PI_RS_WORKER_MODEL_PROFILE_REVISION")
            .env_remove("PI_RS_NATIVE_EXTENSION_FLAGS")
            .current_dir(&self.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("Could not start Pi: {e}"))?;
        let mut stdin = process.stdin.take().expect("piped input");
        let stdout = process.stdout.take().expect("piped output");
        let stderr = process.stderr.take().expect("piped errors");
        let input = async move {
            let _ = stdin.write_all(format!("Task: {prompt}").as_bytes()).await;
            drop(stdin);
        };
        async fn read(mut stream: impl tokio::io::AsyncRead + Unpin) -> std::io::Result<String> {
            let mut bytes = Vec::new();
            (&mut stream)
                .take(1024 * 1024)
                .read_to_end(&mut bytes)
                .await?;
            // Keep draining both pipes even when a child exceeds the capture cap.
            tokio::io::copy(&mut stream, &mut tokio::io::sink()).await?;
            Ok(String::from_utf8_lossy(&bytes).trim().to_owned())
        }
        let output = async {
            let (_, stdout, stderr, status) =
                tokio::join!(input, read(stdout), read(stderr), process.wait());
            Ok::<_, std::io::Error>((status?, stdout?, stderr?))
        };
        let (status, answer, error) = tokio::select! {
            biased;
            _ = stop.cancelled() => {
                // Give Pi an opportunity to interrupt an active shell tool and
                // reap its children before forcibly stopping the worker.
                #[cfg(unix)]
                if let Some(id) = process.id() {
                    unsafe { libc::kill(id as i32, libc::SIGINT); }
                }
                #[cfg(not(unix))]
                let _ = process.start_kill();
                if tokio::time::timeout(Duration::from_secs(3), process.wait()).await.is_err() {
                    let _ = process.kill().await;
                }
                return Err("Task aborted".into());
            }
            result = output => result.map_err(|e| e.to_string())?,
        };
        if !status.success() || answer.is_empty() {
            let detail = if error.is_empty() { answer } else { error };
            return Err(format!(
                "Pi returned no successful answer ({status}). {detail}"
            ));
        }
        Ok(answer)
    }
}
