use crate::{ipc, onboard};
use clinqy_core::provider::Provider;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::windows::IconExtWindows;
use tao::window::{Icon, WindowBuilder};
use tokio::sync::oneshot;
use wry::{WebContext, WebViewBuilder};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    Start { model: bool, extension: bool },
    Cancel,
    Finish,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Working,
    Ready,
    NeedsAction,
}

#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Progress {
    Step { name: String, status: Status, detail: String },
    Finished { complete: bool, cancelled: bool },
}

enum SetupEvent {
    Action(Action),
    Progress(Progress),
}

pub fn show() -> anyhow::Result<()> {
    clinqy_windows::init_process();
    let runtime = crate::cli::rt();
    let event_loop = EventLoopBuilder::<SetupEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let window = WindowBuilder::new()
        .with_title("Clinqy setup")
        .with_window_icon(Icon::from_resource(1, None).ok())
        .with_inner_size(LogicalSize::new(650, 610))
        .with_min_inner_size(LogicalSize::new(430, 440))
        .build(&event_loop)?;
    let mut context = WebContext::new(Some(clinqy_core::paths::local_dir().join("SetupWebView2")));
    let view = WebViewBuilder::with_web_context(&mut context)
        .with_html(include_str!("ui/web/installer-setup.html"))
        .with_ipc_handler(move |req| {
            if let Ok(action) = serde_json::from_str(req.body()) {
                let _ = proxy.send_event(SetupEvent::Action(action));
            }
        })
        .build(&window)?;
    let proxy = event_loop.create_proxy();
    let mut cancel = None::<oneshot::Sender<()>>;
    let mut busy = false;

    event_loop.run(move |event, _, control| {
        let _ = &context;
        *control = ControlFlow::Wait;
        match event {
            Event::UserEvent(SetupEvent::Action(Action::Start { model, extension })) if !busy => {
                busy = true;
                let (sender, receiver) = oneshot::channel();
                cancel = Some(sender);
                let proxy = proxy.clone();
                runtime.spawn(async move {
                    let report = |progress| {
                        let _ = proxy.send_event(SetupEvent::Progress(progress));
                    };
                    let result = tokio::select! {
                        biased;
                        _ = receiver => Progress::Finished { complete: false, cancelled: true },
                        complete = run(model, extension, &report) => Progress::Finished { complete, cancelled: false },
                    };
                    report(result);
                });
            }
            Event::UserEvent(SetupEvent::Progress(progress)) => {
                if matches!(&progress, Progress::Finished { .. }) {
                    busy = false;
                    cancel = None;
                }
                if let Ok(message) = serde_json::to_string(&progress) {
                    let _ = view.evaluate_script(&format!("window.reportProgress({message})"));
                }
            }
            Event::UserEvent(SetupEvent::Action(Action::Finish)) if !busy => *control = ControlFlow::Exit,
            Event::UserEvent(SetupEvent::Action(Action::Cancel))
            | Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                if let Some(sender) = cancel.take() {
                    let _ = sender.send(());
                } else if !busy {
                    *control = ControlFlow::Exit;
                }
            }
            _ => {}
        }
    });
}

async fn run(model: bool, extension: bool, report: &(impl Fn(Progress) + Sync)) -> bool {
    let step = |name: &str, status, detail: &str| {
        report(Progress::Step { name: name.into(), status, detail: detail.into() });
    };

    step("Clinqy app", Status::Working, "Waiting for Clinqy to start.");
    if ipc::ensure_app().await.is_err() {
        step("Clinqy app", Status::NeedsAction, "Open Clinqy from the Start menu and retry.");
        return false;
    }
    step("Clinqy app", Status::Ready, "Running");

    step("Model", Status::Working, "Checking the selected model.");
    let provider = Provider::current();
    let model_ready = if !model {
        step("Model", Status::NeedsAction, "Model test skipped. Enable the test and retry when you're ready.");
        false
    } else {
        match onboard::check_model(provider).await {
            onboard::ModelCheck::Ready(_) => {
                step("Model", Status::Ready, &format!("{} answered.", onboard::short_name(provider)));
                true
            }
            onboard::ModelCheck::NeedsSetup(action) => {
                let action = if provider == Provider::Ollama {
                    "Start Ollama and make sure the configured model is installed."
                } else {
                    &action
                };
                step("Model", Status::NeedsAction, action);
                false
            }
            onboard::ModelCheck::NoReply(_) => {
                let action = if provider.is_cli() {
                    format!("{} didn't answer. Open it in a terminal, check that you're signed in, then retry.", onboard::short_name(provider))
                } else {
                    "The model didn't answer. Check the model and connection settings in Clinqy, then retry.".into()
                };
                step("Model", Status::NeedsAction, &action);
                false
            }
        }
    };

    let mut agents_ready = true;
    let agents = onboard::installed_agents();
    if agents.is_empty() {
        step("Coding agents", Status::Ready, "No coding agents detected.");
    }
    for agent in agents {
        let name = onboard::AGENT_ROWS.iter().find(|entry| entry.0 == agent).map_or(agent, |entry| entry.1);
        step(name, Status::Working, "Connecting Clinqy.");
        match onboard::connect(agent).await {
            Ok(_) => step(name, Status::Ready, "Connected. Restart this agent to load Clinqy's tools."),
            Err(action) => {
                agents_ready = false;
                let detail = if matches!(agent, "claude" | "agy") {
                    "Check the agent's MCP settings and retry. Use clinqy connect in a terminal to see the agent's response."
                } else {
                    &action
                };
                step(name, Status::NeedsAction, detail);
            }
        }
    }

    step("Browser extension", Status::Working, "Checking for a connection.");
    let extension_ready = if onboard::extension_connected().await {
        step("Browser extension", Status::Ready, "Connected.");
        true
    } else {
        let supported = ["Google Chrome", "Microsoft Edge", "Brave"];
        let browser = clinqy_windows::apps::default_browser().filter(|name| supported.contains(&name.as_str()))
            .or_else(|| supported.into_iter().find(|name| {
                clinqy_windows::apps::find_running(name).is_some() || clinqy_windows::apps::find_installed(name).is_some()
            }).map(str::to_owned));
        if let Some(browser) = browser {
            let auto = extension && model_ready;
            let connected = if auto {
                step("Browser extension", Status::Working, &format!("Opening {browser}. Clinqy will use the mouse to load the extension."));
                let call = ipc::call("installer-extension", json!({ "browser": browser }), |_| {});
                let _ = tokio::time::timeout(Duration::from_secs(120), call).await;
                onboard::wait_for_extension().await
            } else {
                false
            };
            if connected {
                step("Browser extension", Status::Ready, "Connected.");
            } else {
                let folder = crate::setup::extension_dir()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "the extension folder in your Clinqy installation".into());
                let page = match browser.as_str() {
                    "Microsoft Edge" => "edge://extensions",
                    "Brave" => "brave://extensions",
                    _ => "chrome://extensions",
                };
                step("Browser extension", Status::NeedsAction, &format!(
                    "Open {page}, turn on Developer mode, select Load unpacked, and choose {folder}. Then retry."
                ));
            }
            connected
        } else {
            step("Browser extension", Status::NeedsAction, "Open or install Chrome, Microsoft Edge, or Brave, then retry.");
            false
        }
    };
    model_ready && agents_ready && extension_ready
}
