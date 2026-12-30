//! Entry point for Pi's native executable extension protocol.
mod child;
mod command;
mod jobs;
mod session;
mod worker;

use async_trait::async_trait;
use pi_rs_core::{
    AgentActivityOutcome, AgentBeforeSettle, BoundaryDecision, BoundaryDraft, ContextChange,
    ContextContent, ContextRequest, CustomMessage, DiscoveredResources, Extension, ExtensionResult,
    ExtensionState, LifecycleEvent, Outcome, RequestPurpose, ResourceDiscoveryEvent, Tool,
    ToolContext, ToolSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use session::Session;
use std::{io, sync::Arc};
use uuid::Uuid;
use worker::Call;

struct Pstack;
struct Task;
struct Await;

fn err(e: io::Error) -> String {
    format!("pstack: {e}")
}

#[async_trait]
impl Extension for Pstack {
    fn id(&self) -> &str {
        "pstack"
    }

    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        vec![Arc::new(Task), Arc::new(Await)]
    }

    fn commands(&self) -> &[&str] {
        &["pstack"]
    }

    fn command_description(&self, _: &str) -> Option<&str> {
        Some("Run a pstack skill, e.g. /pstack tdd <task>. Default: poteto-mode.")
    }

    fn supports_command_effects(&self) -> bool {
        true
    }

    fn command_effects(
        &self,
        _: &str,
        arguments: &str,
        _: Option<&ExtensionState>,
    ) -> ExtensionResult<pi_rs_core::ExtensionCommandEffects> {
        command::pstack(arguments)
    }

    fn handles_resource_discovery(&self) -> bool {
        true
    }

    async fn discover_resources(
        &self,
        event: &ResourceDiscoveryEvent,
        _: Option<&ExtensionState>,
    ) -> ExtensionResult<DiscoveredResources> {
        Session::update(|s| s.cwd = event.cwd.clone()).map_err(err)?;
        Ok(DiscoveredResources {
            skill_paths: child::skills().into_iter().collect(),
            ..Default::default()
        })
    }

    fn handles_autocomplete(&self) -> bool {
        true
    }

    async fn autocomplete(
        &self,
        _: &str,
        call: &pi_rs_core::AutocompleteCall,
    ) -> ExtensionResult<Option<pi_rs_core::AutocompleteReply>> {
        Ok(command::complete(call))
    }

    async fn lifecycle_with_host(
        &self,
        event: &LifecycleEvent,
        state: Option<&ExtensionState>,
        host: Arc<dyn pi_rs_core::ToolHost>,
    ) -> ExtensionResult<()> {
        self.lifecycle(event, state).await?;
        if matches!(event, LifecycleEvent::SessionStart { .. }) && host.has_ui() {
            let _ = host
                .ui(pi_rs_core::UiRequest::SetAutocompleteCallback {
                    key: "pstack:command".into(),
                    extension: Some(self.id().into()),
                    triggers: vec!['/'],
                })
                .await;
        }
        Ok(())
    }

    fn handles_lifecycle(&self) -> bool {
        true
    }
    fn handles_session_lifecycle(&self) -> bool {
        true
    }
    fn handles_model_selection(&self) -> bool {
        true
    }

    async fn lifecycle(
        &self,
        event: &LifecycleEvent,
        _: Option<&ExtensionState>,
    ) -> ExtensionResult<()> {
        match event {
            LifecycleEvent::SessionStart { .. } => {
                Session::fresh().and_then(|s| s.save()).map_err(err)?
            }
            LifecycleEvent::ModelSelect { model, .. } => {
                if let (Some(provider), Some(id)) =
                    (model["provider"].as_str(), model["id"].as_str())
                {
                    Session::update(|s| s.selected = Some((provider.into(), id.into())))
                        .map_err(err)?;
                }
            }
            LifecycleEvent::ThinkingLevelSelect { level, .. } => {
                Session::update(|s| s.thinking = Some(level.clone())).map_err(err)?
            }
            LifecycleEvent::AgentStart {
                session_id, model, ..
            } => {
                Session::update(|s| {
                    if s.id.is_some_and(|id| id != *session_id) {
                        s.generation = Uuid::new_v4();
                        s.selected = None;
                        s.thinking = None;
                    }
                    s.id = Some(*session_id);
                    s.model = model.clone();
                    s.tools.clear();
                })
                .map_err(err)?;
            }
            LifecycleEvent::AgentSettled { aborted: true }
            | LifecycleEvent::AgentEnd {
                state: pi_rs_core::RunState::Cancelled,
                ..
            } => {
                worker::request(Call::Abort).await.map_err(err)?;
            }
            LifecycleEvent::SessionShutdown { .. } => {
                if let Ok(state) = Session::current() {
                    let result = worker::request(Call::Shutdown).await;
                    Session::remove(session::owner(), state.generation);
                    result.map_err(err)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn before_request(
        &self,
        request: &mut ContextRequest<'_>,
        purpose: RequestPurpose,
        _: Option<&ExtensionState>,
    ) -> ExtensionResult<ContextChange> {
        // ToolHost::tools also contains registered-but-inactive tools. Only the
        // model request tells us what the parent actually exposed for this turn.
        if matches!(purpose, RequestPurpose::Turn) && request.tools.iter().any(|t| t.name == "Task")
        {
            Session::update(|s| {
                s.model = request.model.clone();
                s.tools = request.tools.iter().map(|spec| spec.name.clone()).collect();
            })
            .map_err(err)?;
        }
        Ok(ContextChange::Unchanged)
    }

    fn handles_agent_before_settle(&self) -> bool {
        true
    }

    async fn agent_before_settle(
        &self,
        event: &AgentBeforeSettle,
        _: Option<&ExtensionState>,
    ) -> ExtensionResult<BoundaryDecision> {
        if !matches!(event.outcome, AgentActivityOutcome::Completed) {
            worker::request(Call::Abort).await.map_err(err)?;
            return Ok(BoundaryDecision::default());
        }
        let Some(Outcome::Succeeded(report)) = worker::request(Call::Finish).await.map_err(err)?
        else {
            return Ok(BoundaryDecision::default());
        };
        let mut entries = event.entries.clone();
        entries.push(BoundaryDraft::CustomMessage {
            message: CustomMessage {
                custom_type: "pstack-task".into(),
                content: ContextContent::Text(format!(
                    "Background Task results (subagent output):\n{report}"
                )),
                display: true,
                details: None,
            },
        });
        Ok(BoundaryDecision {
            entries: Some(entries),
            should_continue: Some(true),
        })
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct TaskArgs {
    #[serde(default)]
    description: String,
    prompt: String,
    subagent_type: Option<String>,
    model: Option<String>,
    readonly: Option<bool>,
    #[serde(default)]
    run_in_background: bool,
    resume: Option<Uuid>,
    cwd: Option<String>,
    environment: Option<String>,
}

#[derive(Serialize, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct AwaitArgs {
    task_ids: Vec<Uuid>,
    timeout_seconds: Option<f64>,
}

#[async_trait]
impl Tool for Task {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "Task".into(),
            description: format!(
                "Run a local pstack subagent in an isolated Pi session. Give it a self-contained \
                 prompt. Set run_in_background=true to get a task_id immediately, continue other \
                 work and use Await to collect results. Agents: {}.",
                child::agent_names()
            ),
            parameters: json!({
                "type":"object", "required":["prompt"], "additionalProperties":false,
                "properties":{
                    "description":{"type":"string","maxLength":256,"description":"Short task label"},
                    "prompt":{"type":"string","minLength":1,"description":"Full instructions for the child"},
                    "subagent_type":{"type":"string","description":"Agent name, default generalPurpose"},
                    "model":{"type":"string","maxLength":512,"description":"Pi provider/model[:thinking] or inherit-parent (default). Unavailable aliases fall back to the parent with a note."},
                    "readonly":{"type":"boolean","description":"Only allow file inspection tools"},
                    "run_in_background":{"type":"boolean","description":"Return immediately with a task_id"},
                    "resume":{"type":"string","description":"Continue a finished task_id in its existing session"},
                    "cwd":{"type":"string","description":"Working directory inside the workspace"},
                    "environment":{"type":"string","enum":["local"]}
                }
            }),
        }
    }

    async fn invoke(&self, arguments: Value, context: ToolContext) -> Outcome {
        let args: TaskArgs = match serde_json::from_value(arguments) {
            Ok(args) => args,
            Err(e) => return Outcome::Failed(format!("Invalid Task: {e}")),
        };
        let resume = args.resume;
        match worker::request(Call::Task(context.operation_id, args)).await {
            Ok(Some(outcome)) => outcome,
            Ok(None) => match resume {
                Some(id) => Outcome::Failed(format!("Unknown task_id {id} in this session")),
                None => Outcome::Failed("No active pi-rs session for Task".into()),
            },
            Err(e) => Outcome::Failed(err(e)),
        }
    }
}

#[async_trait]
impl Tool for Await {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "Await".into(),
            description:
                "Collect background Task results. Omit task_ids to wait for all outstanding \
                          reports. A timeout returns running jobs without stopping them."
                    .into(),
            parameters: json!({
                "type":"object", "additionalProperties":false,
                "properties":{
                    "task_ids":{"type":"array","items":{"type":"string"},"description":"Task IDs to collect, in order"},
                    "timeout_seconds":{"type":"number","minimum":0,"description":"Total time to wait. Use 0 to poll."}
                }
            }),
        }
    }

    async fn invoke(&self, arguments: Value, context: ToolContext) -> Outcome {
        let args: AwaitArgs = match serde_json::from_value(arguments) {
            Ok(args) => args,
            Err(e) => return Outcome::Failed(format!("Invalid Await: {e}")),
        };
        let first = args.task_ids.first().copied();
        match worker::request(Call::Await(context.operation_id, args)).await {
            Ok(Some(outcome)) => outcome,
            Ok(None) => match first {
                Some(id) => Outcome::Failed(format!("Unknown task_id {id} in this session")),
                None => Outcome::Succeeded("No outstanding tasks.".into()),
            },
            Err(e) => Outcome::Failed(err(e)),
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let argv = std::env::args().collect::<Vec<_>>();
    if let [_, mode, owner, generation] = argv.as_slice()
        && mode == "--pstack-worker"
    {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(worker::serve(owner.parse()?, generation.parse()?))?;
    } else {
        pi_rs_extensions::serve_extension(Arc::new(Pstack))?;
    }
    Ok(())
}
