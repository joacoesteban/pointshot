use crate::capture::{CaptureRequest, CapturedImage, DisplaySlice};
use crate::platform::Accessibility;
use crate::tree::{Aim, Frame, Step, Tree};
use serde::Serialize;
use std::sync::mpsc;
use tokio::sync::oneshot;

type Node = <Accessibility as Tree>::Node;

type Job = Box<dyn FnOnce(&mut Session) + Send>;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Target {
    pub frame: Frame,
    pub label: String,
}

// The aimed node, and the window it sits in for the overlay's Window mode.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Aimed {
    #[serde(flatten)]
    pub node: Target,
    pub window: Option<Target>,
}

// Where a capture came from: the library files it under the app, titled by the window, as the extension does with sites and pages.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Source {
    pub app: String,
    pub title: String,
}

#[derive(Default)]
struct Session {
    tree: Option<Accessibility>,
    aim: Aim<Node>,
}

impl Session {
    fn connect(&mut self) -> anyhow::Result<()> {
        if self.tree.is_none() {
            self.tree = Some(Accessibility::connect()?);
        }
        self.aim = Aim::default();
        Ok(())
    }

    fn step(&mut self, step: Step) -> Option<Aimed> {
        let tree = self.tree.as_ref()?;
        self.aim = std::mem::take(&mut self.aim).step(tree, step);
        let node = self.aim.node.as_ref()?;
        let target = |node: &Node| {
            Some(Target {
                frame: tree.frame(node)?,
                label: tree.label(node),
            })
        };
        Some(Aimed {
            node: target(node)?,
            window: target(&tree.window(node)),
        })
    }

    // An area or a display has no picked node, so the source is whatever shows at the frame's center.
    fn finish(&mut self, frame: Option<Frame>, window_mode: bool) -> (Source, Option<u32>) {
        let (source, window_id) = match (self.tree.as_ref(), frame) {
            (Some(tree), Some(frame)) => {
                let picked = match window_mode {
                    true => self.aim.node.clone().or_else(|| tree.at(frame.center())),
                    false => tree.at(frame.center()),
                };
                match picked {
                    Some(node) => (
                        tree.source(&node),
                        match window_mode {
                            true => tree.window_id(&node),
                            false => None,
                        },
                    ),
                    None => (Source::default(), None),
                }
            }
            _ => (Source::default(), None),
        };
        self.tree.iter().for_each(Accessibility::release);
        self.aim = Aim::default();
        (source, window_id)
    }

    fn capture(&self, request: CaptureRequest) -> anyhow::Result<CapturedImage> {
        self.tree
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the accessibility tree is not connected"))?
            .capture(request)
    }

    fn capture_displays(&self) -> anyhow::Result<Vec<DisplaySlice>> {
        self.tree
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the accessibility tree is not connected"))?
            .capture_displays()
    }
}

// The platforms' accessibility handles are bound to the thread that made them, so one thread owns them and runs every job.
pub struct Picker {
    jobs: mpsc::Sender<Job>,
}

impl Picker {
    pub fn spawn() -> Self {
        let (jobs, queue) = mpsc::channel::<Job>();
        std::thread::spawn(move || {
            let mut session = Session::default();
            queue.into_iter().for_each(|job| job(&mut session));
        });
        Self { jobs }
    }

    async fn run<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Session) -> R + Send + 'static,
    ) -> R {
        let (reply, answer) = oneshot::channel();
        self.jobs
            .send(Box::new(move |session| {
                reply.send(job(session)).ok();
            }))
            .expect("the picker thread lives as long as the app");
        answer.await.expect("the picker thread answers every job")
    }

    pub async fn connect(&self) -> anyhow::Result<()> {
        self.run(Session::connect).await
    }

    pub async fn step(&self, step: Step) -> Option<Aimed> {
        self.run(move |session| session.step(step)).await
    }

    pub async fn finish(&self, frame: Option<Frame>, window_mode: bool) -> (Source, Option<u32>) {
        self.run(move |session| session.finish(frame, window_mode))
            .await
    }

    pub async fn capture(&self, request: CaptureRequest) -> anyhow::Result<CapturedImage> {
        self.run(move |session| session.capture(request)).await
    }

    pub async fn capture_displays(&self) -> anyhow::Result<Vec<DisplaySlice>> {
        self.run(|session| session.capture_displays()).await
    }
}
