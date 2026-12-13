use crate::capture::{CaptureRequest, CapturedImage, DisplaySlice};
use crate::platform::Accessibility;
#[cfg(target_os = "macos")]
use crate::tree::Point;
use crate::tree::{Aim, Cached, Frame, Step, Tree};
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

// The aimed node, and whether the tree just started building for an app that hides it until asked, so the aim is worth taking again once it has.
#[derive(Default)]
pub struct StepOutcome {
    pub aimed: Option<Aimed>,
    // Only macOS builds an app's tree on demand.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub reaim: bool,
}

#[derive(Default)]
struct Session {
    tree: Option<Accessibility>,
    aim: Aim<Node>,
    active: bool,
    // Only macOS schedules a late reaim that yields to arrow-key walks.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    walked: bool,
}

impl Session {
    fn connect(&mut self) -> anyhow::Result<()> {
        if self.tree.is_none() {
            self.tree = Some(Accessibility::connect()?);
        }
        self.aim = Aim::default();
        self.active = false;
        self.walked = false;
        Ok(())
    }

    fn prepare(&mut self) -> bool {
        self.active = true;
        self.walked = false;
        self.tree.as_ref().is_some_and(Accessibility::prepare)
    }

    fn step(&mut self, step: Step) -> StepOutcome {
        let Some(tree) = self.tree.as_ref().filter(|_| self.active) else {
            return StepOutcome::default();
        };
        tree.clear_cache();
        self.walked = !matches!(step, Step::Point(_));
        let cached = Cached::new(tree);
        self.aim = std::mem::take(&mut self.aim).step_in(&cached, step);
        let reaim = tree.take_newly_exposed();
        let target = |node: &Node| {
            Some(Target {
                frame: cached.frame(node)?,
                label: cached.label(node),
            })
        };
        let aimed = self.aim.node.as_ref().and_then(|node| {
            Some(Aimed {
                node: target(node)?,
                window: target(&cached.window(node)),
            })
        });
        StepOutcome { aimed, reaim }
    }

    // A walk with the arrows outranks the pointer, so a late reaim leaves it be.
    #[cfg(target_os = "macos")]
    fn reaim(&mut self, point: Point) -> Option<Option<Aimed>> {
        match self.active && !self.walked {
            true => Some(self.step(Step::Point(point)).aimed),
            false => None,
        }
    }

    // An area or a display has no picked node, so the source is whatever shows at the frame's center.
    fn finish(&mut self, frame: Option<Frame>, window_mode: bool) -> (Source, Option<u32>) {
        self.active = false;
        self.walked = false;
        self.tree.iter().for_each(Accessibility::clear_cache);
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

    pub async fn prepare(&self) -> bool {
        self.run(Session::prepare).await
    }

    pub async fn step(&self, step: Step) -> StepOutcome {
        self.run(move |session| session.step(step)).await
    }

    #[cfg(target_os = "macos")]
    pub async fn reaim(&self, point: Point) -> Option<Option<Aimed>> {
        self.run(move |session| session.reaim(point)).await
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
