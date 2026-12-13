use serde::{Deserialize, Serialize};
use std::cell::RefCell;

// Bounds on the walk, so a cyclic or pathologically deep tree cannot hang the picker or overflow its stack.
const MAX_DEPTH: usize = 32;
const MAX_VISITED: usize = 256;
const MAX_ANCESTORS: usize = 128;

// In the platform's screen units, from the top-left corner of the main display: points on macOS, physical pixels elsewhere.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
pub struct Frame {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Frame {
    pub fn contains(&self, Point { x, y }: Point) -> bool {
        (self.x..self.x + self.width).contains(&x) && (self.y..self.y + self.height).contains(&y)
    }

    pub fn center(&self) -> Point {
        Point {
            x: self.x + self.width / 2.,
            y: self.y + self.height / 2.,
        }
    }

    pub fn rendered(&self) -> bool {
        self.width > 0. && self.height > 0.
    }

    pub fn intersect(&self, other: &Self) -> Option<Self> {
        if !self.rendered() || !other.rendered() {
            return None;
        }
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let width = (self.x + self.width).min(other.x + other.width) - x;
        let height = (self.y + self.height).min(other.y + other.height) - y;
        (width > 0. && height > 0.).then_some(Frame {
            x,
            y,
            width,
            height,
        })
    }

    // Rounded to whole units, so frames that differ by a fraction count as one.
    fn same(&self, other: &Self) -> bool {
        let units = |frame: &Self| {
            [frame.x, frame.y, frame.width, frame.height].map(|value| value.round() as i64)
        };
        units(self) == units(other)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Bounds {
    Visible(Frame),
    Empty,
    // Only macOS clips frames against scroll areas and windows today.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Clipped,
}

pub trait Tree {
    type Node: Clone + PartialEq;

    fn at(&self, point: Point) -> Option<Self::Node>;
    fn parent(&self, node: &Self::Node) -> Option<Self::Node>;
    fn children(&self, node: &Self::Node) -> Vec<Self::Node>;
    fn frame(&self, node: &Self::Node) -> Option<Frame>;
    fn label(&self, node: &Self::Node) -> String;

    // Distinguishes a scrolled-off node from a zero-area wrapper so the walk does not open off-screen subtrees.
    fn bounds(&self, node: &Self::Node) -> Bounds {
        match self.frame(node) {
            Some(frame) if frame.rendered() => Bounds::Visible(frame),
            _ => Bounds::Empty,
        }
    }

    // Every platform's parent() stops below the application or the desktop, so the last ancestor is the top-level window.
    fn window(&self, node: &Self::Node) -> Self::Node {
        std::iter::successors(Some(node.clone()), |node| self.parent(node))
            .take(MAX_ANCESTORS + 1)
            .last()
            .unwrap_or_else(|| node.clone())
    }
}

type Memo<K, V> = RefCell<Vec<(K, V)>>;

// Remembers the tree's answers for one step, which asks after the same nodes many times over.
pub struct Cached<'a, T: Tree> {
    tree: &'a T,
    bounds: Memo<T::Node, Bounds>,
    parents: Memo<T::Node, Option<T::Node>>,
    children: Memo<T::Node, Vec<T::Node>>,
}

impl<'a, T: Tree> Cached<'a, T> {
    pub fn new(tree: &'a T) -> Self {
        Self {
            tree,
            bounds: RefCell::default(),
            parents: RefCell::default(),
            children: RefCell::default(),
        }
    }
}

// The borrow ends before fetch runs, since a platform's answer may ask the cache again.
fn memoized<K: Clone + PartialEq, V: Clone>(
    memo: &Memo<K, V>,
    key: &K,
    fetch: impl FnOnce() -> V,
) -> V {
    let hit = memo
        .borrow()
        .iter()
        .find(|(known, _)| known == key)
        .map(|(_, value)| value.clone());
    hit.unwrap_or_else(|| {
        let value = fetch();
        memo.borrow_mut().push((key.clone(), value.clone()));
        value
    })
}

impl<T: Tree> Tree for Cached<'_, T> {
    type Node = T::Node;

    fn at(&self, point: Point) -> Option<T::Node> {
        self.tree.at(point)
    }

    fn parent(&self, node: &T::Node) -> Option<T::Node> {
        memoized(&self.parents, node, || self.tree.parent(node))
    }

    fn children(&self, node: &T::Node) -> Vec<T::Node> {
        memoized(&self.children, node, || self.tree.children(node))
    }

    fn bounds(&self, node: &T::Node) -> Bounds {
        memoized(&self.bounds, node, || self.tree.bounds(node))
    }

    fn frame(&self, node: &T::Node) -> Option<Frame> {
        match self.bounds(node) {
            Bounds::Visible(frame) => Some(frame),
            Bounds::Empty | Bounds::Clipped => None,
        }
    }

    fn label(&self, node: &T::Node) -> String {
        self.tree.label(node)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Aim<N> {
    pub node: Option<N>,
    pub trail: Vec<N>,
}

impl<N> Default for Aim<N> {
    fn default() -> Self {
        Self {
            node: None,
            trail: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Point(Point),
    Up,
    Down,
    Previous,
    Next,
}

impl<N: Clone + PartialEq> Aim<N> {
    #[cfg(test)]
    pub fn step<T: Tree<Node = N>>(self, tree: &T, step: Step) -> Self {
        self.step_in(&Cached::new(tree), step)
    }

    pub fn step_in<T: Tree<Node = N>>(self, tree: &Cached<'_, T>, step: Step) -> Self {
        match (self, step) {
            (_, Step::Point(point)) => Self {
                node: tree.at(point),
                trail: Vec::new(),
            },
            (
                Self {
                    node: Some(node),
                    trail,
                },
                Step::Up,
            ) => match above(tree, &node) {
                Some(parent) => Self {
                    node: Some(parent),
                    trail: [vec![node], trail].concat(),
                },
                None => Self {
                    node: Some(node),
                    trail,
                },
            },
            (aim @ Self { node: Some(_), .. }, Step::Down) => match aim.trail.split_first() {
                Some((child, rest)) => Self {
                    node: Some(child.clone()),
                    trail: rest.to_vec(),
                },
                None => {
                    let child = aim.node.as_ref().and_then(|node| below(tree, node));
                    aim.land(child)
                }
            },
            (aim @ Self { node: Some(_), .. }, Step::Previous) => {
                let sibling = aim.sibling(tree, -1);
                aim.land(sibling)
            }
            (aim @ Self { node: Some(_), .. }, Step::Next) => {
                let sibling = aim.sibling(tree, 1);
                aim.land(sibling)
            }
            (aim, _) => aim,
        }
    }

    fn land(self, node: Option<N>) -> Self {
        match node {
            Some(node) => Self {
                node: Some(node),
                trail: Vec::new(),
            },
            None => self,
        }
    }

    fn sibling<T: Tree<Node = N>>(&self, tree: &T, offset: isize) -> Option<N> {
        let node = wrapper(tree, self.node.as_ref()?);
        let siblings = rendered(tree, tree.children(&tree.parent(&exposed(tree, &node))?));
        let index = siblings.iter().position(|sibling| *sibling == node)?;
        siblings.get(index.checked_add_signed(offset)?).cloned()
    }
}

// A node with no area shows nothing, so the walk passes through it to its children.
fn visible<T: Tree>(tree: &T, node: &T::Node) -> bool {
    matches!(tree.bounds(node), Bounds::Visible(_))
}

// Nodes on the same frame look alike, as nested containers do, so the walk takes them as one step.
fn twins<T: Tree>(tree: &T, node: &T::Node, other: &T::Node) -> bool {
    matches!((tree.bounds(node), tree.bounds(other)), (Bounds::Visible(a), Bounds::Visible(b)) if a.same(&b))
}

fn ancestors<'a, T: Tree>(tree: &'a T, node: &T::Node) -> impl Iterator<Item = T::Node> + 'a {
    std::iter::successors(tree.parent(node), |node| tree.parent(node)).take(MAX_ANCESTORS)
}

// The nodes as the walk sees them: empty wrappers open into their children, clipped subtrees are dropped.
// The budget counts the nodes opened, so a wide list of visible siblings is never cut short.
fn rendered<T: Tree>(tree: &T, nodes: Vec<T::Node>) -> Vec<T::Node> {
    fn flatten<T: Tree>(
        tree: &T,
        nodes: Vec<T::Node>,
        depth: usize,
        budget: &mut usize,
    ) -> Vec<T::Node> {
        nodes
            .into_iter()
            .flat_map(|node| match tree.bounds(&node) {
                Bounds::Visible(_) => vec![node],
                Bounds::Clipped => Vec::new(),
                Bounds::Empty if depth < MAX_DEPTH && *budget > 0 => {
                    *budget -= 1;
                    flatten(tree, tree.children(&node), depth + 1, budget)
                }
                Bounds::Empty => Vec::new(),
            })
            .collect()
    }
    let mut budget = MAX_VISITED;
    flatten(tree, nodes, 0, &mut budget)
}

// Above the node, past the ancestors on its frame, then up through those on the frame it lands on.
fn above<T: Tree>(tree: &T, node: &T::Node) -> Option<T::Node> {
    let mut ancestors = ancestors(tree, node)
        .filter(|ancestor| visible(tree, ancestor))
        .skip_while(|ancestor| twins(tree, node, ancestor));
    let parent = ancestors.next()?;
    Some(
        ancestors
            .take_while(|ancestor| twins(tree, &parent, ancestor))
            .last()
            .unwrap_or(parent),
    )
}

// The node's only child, when it sits on the same frame, as in nested containers.
fn nested_in<T: Tree>(tree: &T, node: &T::Node) -> Option<T::Node> {
    match rendered(tree, tree.children(node)).as_slice() {
        [child] if twins(tree, node, child) => Some(child.clone()),
        _ => None,
    }
}

fn innermost<T: Tree>(tree: &T, node: T::Node) -> T::Node {
    let mut node = node;
    for _ in 0..MAX_DEPTH {
        match nested_in(tree, &node) {
            Some(child) => node = child,
            None => break,
        }
    }
    node
}

// The first descendant off the node's frame, past the wrappers and overlays on it, then in as far as its frame goes.
fn below<T: Tree>(tree: &T, node: &T::Node) -> Option<T::Node> {
    fn descend<T: Tree>(
        tree: &T,
        on: &T::Node,
        nodes: Vec<T::Node>,
        depth: usize,
        budget: &mut usize,
    ) -> Option<T::Node> {
        nodes.into_iter().find_map(|node| match tree.bounds(&node) {
            Bounds::Visible(_) if !twins(tree, on, &node) => Some(innermost(tree, node)),
            Bounds::Clipped => None,
            _ if depth < MAX_DEPTH && *budget > 0 => {
                *budget -= 1;
                descend(tree, on, tree.children(&node), depth + 1, budget)
            }
            _ => None,
        })
    }
    let mut budget = MAX_VISITED;
    descend(tree, node, tree.children(node), 0, &mut budget)
}

// The outermost of the wrappers around the node.
fn wrapper<T: Tree>(tree: &T, node: &T::Node) -> T::Node {
    let mut node = node.clone();
    for _ in 0..MAX_ANCESTORS {
        match ancestors(tree, &node).find(|ancestor| visible(tree, ancestor)) {
            Some(parent) if nested_in(tree, &parent).as_ref() == Some(&node) => node = parent,
            _ => break,
        }
    }
    node
}

// The top of the parents with no area above the node, whose parent's children flatten to the node's siblings.
fn exposed<T: Tree>(tree: &T, node: &T::Node) -> T::Node {
    let mut node = node.clone();
    for _ in 0..MAX_ANCESTORS {
        match tree.parent(&node) {
            Some(parent)
                if tree.bounds(&parent) == Bounds::Empty && tree.parent(&parent).is_some() =>
            {
                node = parent
            }
            _ => break,
        }
    }
    node
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture;

    // 0 is the window, 1 to 3 its children side by side, 4 a child of 2, 5 an empty child of 1.
    // 3 holds 6, with no area, which holds 7 on the frame of 3, which holds 8.
    // 11 is a leaf on the frame of 2, before 4.
    // 9 is a child of 0 between 2 and 3 with no area, whose child 10 shows.
    impl Tree for Fixture {
        type Node = u8;

        fn at(&self, point: Point) -> Option<u8> {
            [8, 7, 6, 4, 10, 1, 2, 3, 0]
                .into_iter()
                .find(|node| self.frame(node).is_some_and(|frame| frame.contains(point)))
        }

        fn parent(&self, node: &u8) -> Option<u8> {
            match node {
                1..=3 | 9 => Some(0),
                4 => Some(2),
                5 => Some(1),
                6 => Some(3),
                7 => Some(6),
                8 => Some(7),
                10 => Some(9),
                11 => Some(2),
                _ => None,
            }
        }

        fn children(&self, node: &u8) -> Vec<u8> {
            match node {
                0 => vec![1, 2, 9, 3],
                1 => vec![5],
                2 => vec![11, 4],
                3 => vec![6],
                6 => vec![7],
                7 => vec![8],
                9 => vec![10],
                _ => vec![],
            }
        }

        fn frame(&self, node: &u8) -> Option<Frame> {
            let (x, width) = match node {
                0 => (0., 300.),
                1 | 5 => (0., 100.),
                2 | 11 => (100., 100.),
                3 | 6 | 7 => (200., 100.),
                8 => (210., 20.),
                9 | 10 => (190., 5.),
                _ => (120., 20.),
            };
            let height = match node {
                5 | 6 | 9 => 0.,
                _ => 100.,
            };
            Some(Frame {
                x,
                y: 0.,
                width,
                height,
            })
        }

        fn label(&self, node: &u8) -> String {
            node.to_string()
        }
    }

    fn aim(steps: &[Step]) -> Aim<u8> {
        steps
            .iter()
            .fold(Aim::default(), |aim, step| aim.step(&Fixture, *step))
    }

    const ON_4: Step = Step::Point(Point { x: 125., y: 10. });
    const ON_8: Step = Step::Point(Point { x: 215., y: 10. });

    fn from(node: u8, steps: &[Step]) -> Aim<u8> {
        steps.iter().fold(
            Aim {
                node: Some(node),
                trail: Vec::new(),
            },
            |aim, step| aim.step(&Fixture, *step),
        )
    }

    #[test]
    fn pointing_picks_the_deepest_node() {
        assert_eq!(aim(&[ON_4]).node, Some(4));
    }

    #[test]
    fn climbing_keeps_the_trail_down() {
        assert_eq!(aim(&[ON_4, Step::Up, Step::Up]).trail, vec![2, 4]);
        assert_eq!(aim(&[ON_4, Step::Up, Step::Up, Step::Down]).node, Some(2));
        assert_eq!(
            aim(&[ON_4, Step::Up, Step::Up, Step::Down, Step::Down]).node,
            Some(4)
        );
    }

    #[test]
    fn climbing_stops_at_the_window() {
        assert_eq!(aim(&[ON_4, Step::Up, Step::Up, Step::Up]).node, Some(0));
    }

    #[test]
    fn siblings_stop_at_the_ends() {
        assert_eq!(aim(&[ON_4, Step::Up, Step::Previous]).node, Some(1));
        assert_eq!(
            aim(&[ON_4, Step::Up, Step::Previous, Step::Previous]).node,
            Some(1)
        );
        assert_eq!(from(3, &[Step::Next]).node, Some(3));
    }

    #[test]
    fn siblings_reach_the_children_of_a_sibling_with_no_area() {
        assert_eq!(aim(&[ON_4, Step::Up, Step::Next]).node, Some(10));
        assert_eq!(aim(&[ON_4, Step::Up, Step::Next, Step::Next]).node, Some(3));
        assert_eq!(from(10, &[Step::Previous]).node, Some(2));
    }

    #[test]
    fn descending_passes_through_a_child_with_no_area() {
        assert_eq!(below(&Fixture, &9), Some(10));
        assert_eq!(rendered(&Fixture, vec![2, 9, 3]), vec![2, 10, 3]);
    }

    #[test]
    fn climbing_passes_over_a_parent_with_no_area() {
        assert_eq!(from(10, &[Step::Up]).node, Some(0));
    }

    #[test]
    fn climbing_lands_on_the_outermost_of_a_frame() {
        assert_eq!(aim(&[ON_8, Step::Up]).node, Some(3));
        assert_eq!(aim(&[ON_8, Step::Up]).trail, vec![8]);
        assert_eq!(aim(&[ON_8, Step::Up, Step::Down]).node, Some(8));
    }

    #[test]
    fn climbing_passes_the_wrappers_on_the_same_frame() {
        assert_eq!(from(7, &[Step::Up]).node, Some(0));
    }

    #[test]
    fn descending_lands_past_the_wrappers() {
        assert_eq!(from(3, &[Step::Down]).node, Some(8));
        assert_eq!(
            from(
                0,
                &[Step::Down, Step::Next, Step::Next, Step::Next, Step::Down]
            )
            .node,
            Some(8)
        );
    }

    #[test]
    fn descending_passes_an_overlay_on_the_same_frame() {
        assert_eq!(from(2, &[Step::Down]).node, Some(4));
    }

    #[test]
    fn siblings_of_an_inner_wrapper_are_those_of_the_outermost() {
        assert_eq!(from(7, &[Step::Previous]).node, Some(10));
    }

    #[test]
    fn descending_skips_empty_children() {
        assert_eq!(
            aim(&[ON_4, Step::Up, Step::Previous, Step::Down]).node,
            Some(1)
        );
    }

    #[test]
    fn walking_from_nothing_stays_on_nothing() {
        assert_eq!(aim(&[Step::Up, Step::Down, Step::Next]), Aim::default());
    }

    #[test]
    fn finds_the_window_above_a_node() {
        assert_eq!(Fixture.window(&4), 0);
        assert_eq!(Fixture.window(&0), 0);
    }

    fn frame(x: f64, y: f64, width: f64, height: f64) -> Frame {
        Frame {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn intersects_overlapping_frames() {
        let a = frame(0., 0., 10., 10.);
        assert_eq!(
            a.intersect(&frame(5., -5., 10., 10.)),
            Some(frame(5., 0., 5., 5.))
        );
        assert_eq!(
            a.intersect(&frame(2., 3., 4., 5.)),
            Some(frame(2., 3., 4., 5.))
        );
        assert_eq!(
            frame(2., 3., 4., 5.).intersect(&a),
            Some(frame(2., 3., 4., 5.))
        );
    }

    #[test]
    fn frames_that_only_touch_or_are_apart_do_not_intersect() {
        let a = frame(0., 0., 10., 10.);
        assert_eq!(a.intersect(&frame(10., 0., 10., 10.)), None);
        assert_eq!(a.intersect(&frame(0., 10., 10., 10.)), None);
        assert_eq!(a.intersect(&frame(20., 20., 5., 5.)), None);
    }

    #[test]
    fn frames_with_no_area_intersect_nothing() {
        let a = frame(0., 0., 10., 10.);
        assert_eq!(a.intersect(&frame(5., 5., 0., 0.)), None);
        assert_eq!(a.intersect(&frame(5., 5., 0., 3.)), None);
        assert_eq!(a.intersect(&frame(5., 5., -3., 3.)), None);
        assert_eq!(frame(5., 5., 3., -3.).intersect(&a), None);
        assert_eq!(frame(20., 0., -30., 10.).intersect(&a), None);
    }

    // Counts the tree's answers by node, to see how often a walk asks after each.
    struct Counting<'a, T: Tree> {
        tree: &'a T,
        frames: RefCell<Vec<T::Node>>,
        parents: RefCell<Vec<T::Node>>,
        children: RefCell<Vec<T::Node>>,
    }

    impl<'a, T: Tree> Counting<'a, T> {
        fn new(tree: &'a T) -> Self {
            Self {
                tree,
                frames: RefCell::default(),
                parents: RefCell::default(),
                children: RefCell::default(),
            }
        }

        fn most(calls: &RefCell<Vec<T::Node>>) -> usize {
            let calls = calls.borrow();
            calls
                .iter()
                .map(|node| calls.iter().filter(|other| *other == node).count())
                .max()
                .unwrap_or(0)
        }

        fn asked_at_most_once(&self) -> bool {
            [&self.frames, &self.parents, &self.children]
                .into_iter()
                .all(|calls| Self::most(calls) <= 1)
        }

        fn count(calls: &RefCell<Vec<T::Node>>, node: &T::Node) -> usize {
            calls.borrow().iter().filter(|other| *other == node).count()
        }
    }

    impl<T: Tree> Tree for Counting<'_, T> {
        type Node = T::Node;

        fn at(&self, point: Point) -> Option<T::Node> {
            self.tree.at(point)
        }

        fn parent(&self, node: &T::Node) -> Option<T::Node> {
            self.parents.borrow_mut().push(node.clone());
            self.tree.parent(node)
        }

        fn children(&self, node: &T::Node) -> Vec<T::Node> {
            self.children.borrow_mut().push(node.clone());
            self.tree.children(node)
        }

        fn bounds(&self, node: &T::Node) -> Bounds {
            self.frames.borrow_mut().push(node.clone());
            self.tree.bounds(node)
        }

        fn frame(&self, node: &T::Node) -> Option<Frame> {
            self.frames.borrow_mut().push(node.clone());
            self.tree.frame(node)
        }

        fn label(&self, node: &T::Node) -> String {
            self.tree.label(node)
        }
    }

    #[test]
    fn a_step_asks_after_each_node_once() {
        for node in 0..=11 {
            for step in [Step::Up, Step::Down, Step::Previous, Step::Next] {
                let counting = Counting::new(&Fixture);
                let uncached = Aim {
                    node: Some(node),
                    trail: Vec::new(),
                }
                .step(&Fixture, step);
                let aim = Aim {
                    node: Some(node),
                    trail: Vec::new(),
                }
                .step(&counting, step);
                assert_eq!(aim, uncached);
                assert!(
                    counting.asked_at_most_once(),
                    "{step:?} from {node} asked twice"
                );
            }
        }
    }

    #[test]
    fn a_step_shares_its_answers_with_what_follows() {
        let counting = Counting::new(&Fixture);
        let cached = Cached::new(&counting);
        let aim = Aim {
            node: Some(4),
            trail: Vec::new(),
        }
        .step_in(&cached, Step::Up);
        assert_eq!(aim.node, Some(2));
        let frames = Counting::<Fixture>::count(&counting.frames, &2);
        assert_eq!(frames, 1);
        assert_eq!(cached.frame(&2), Fixture.frame(&2));
        assert_eq!(cached.window(&2), 0);
        assert_eq!(cached.frame(&0), Fixture.frame(&0));
        assert_eq!(Counting::<Fixture>::count(&counting.frames, &2), frames);
        assert_eq!(Counting::<Fixture>::count(&counting.parents, &2), 1);
        assert!(counting.asked_at_most_once());
    }

    // A chain from 0 down to LENGTH, or a root with WIDTH leaves, all with no area.
    struct Deep;
    struct Wide;
    const LENGTH: u32 = 1000;
    const WIDTH: u32 = 1000;
    const FLAT: Option<Frame> = Some(Frame {
        x: 0.,
        y: 0.,
        width: 100.,
        height: 0.,
    });

    impl Tree for Deep {
        type Node = u32;

        fn at(&self, _: Point) -> Option<u32> {
            None
        }

        fn parent(&self, node: &u32) -> Option<u32> {
            node.checked_sub(1)
        }

        fn children(&self, node: &u32) -> Vec<u32> {
            match *node < LENGTH {
                true => vec![node + 1],
                false => vec![],
            }
        }

        fn frame(&self, _: &u32) -> Option<Frame> {
            FLAT
        }

        fn label(&self, node: &u32) -> String {
            node.to_string()
        }
    }

    impl Tree for Wide {
        type Node = u32;

        fn at(&self, _: Point) -> Option<u32> {
            None
        }

        fn parent(&self, node: &u32) -> Option<u32> {
            match node {
                0 => None,
                _ => Some(0),
            }
        }

        fn children(&self, node: &u32) -> Vec<u32> {
            match node {
                0 => (1..=WIDTH).collect(),
                _ => vec![],
            }
        }

        fn frame(&self, _: &u32) -> Option<Frame> {
            FLAT
        }

        fn label(&self, node: &u32) -> String {
            node.to_string()
        }
    }

    #[test]
    fn the_walk_stops_at_the_depth_cap() {
        let counting = Counting::new(&Deep);
        assert_eq!(rendered(&counting, vec![0]), Vec::<u32>::new());
        assert!(counting.children.borrow().len() <= MAX_DEPTH + 1);

        let counting = Counting::new(&Deep);
        assert_eq!(below(&counting, &0), None);
        assert!(counting.children.borrow().len() <= MAX_DEPTH + 2);

        assert_eq!(from_in(&Deep, 0, Step::Down).node, Some(0));
        assert_eq!(Deep.window(&LENGTH), LENGTH - MAX_ANCESTORS as u32);
    }

    #[test]
    fn the_walk_stops_at_the_visited_budget() {
        let counting = Counting::new(&Wide);
        assert_eq!(rendered(&counting, vec![0]), Vec::<u32>::new());
        assert!(counting.children.borrow().len() <= MAX_VISITED);

        let counting = Counting::new(&Wide);
        assert_eq!(below(&counting, &0), None);
        assert!(counting.children.borrow().len() <= MAX_VISITED + 1);

        assert_eq!(from_in(&Wide, 0, Step::Down).node, Some(0));
        assert_eq!(from_in(&Wide, 1, Step::Next).node, Some(1));
    }

    // 0 and 1 are each other's parent and only child, on the same frame.
    struct Cycle;

    impl Tree for Cycle {
        type Node = u8;

        fn at(&self, _: Point) -> Option<u8> {
            Some(0)
        }

        fn parent(&self, node: &u8) -> Option<u8> {
            Some(1 - node)
        }

        fn children(&self, node: &u8) -> Vec<u8> {
            vec![1 - node]
        }

        fn frame(&self, _: &u8) -> Option<Frame> {
            Some(frame(0., 0., 100., 100.))
        }

        fn label(&self, node: &u8) -> String {
            node.to_string()
        }
    }

    fn from_in<T: Tree>(tree: &T, node: T::Node, step: Step) -> Aim<T::Node> {
        Aim {
            node: Some(node),
            trail: Vec::new(),
        }
        .step(tree, step)
    }

    #[test]
    fn a_cycle_ends_the_walk() {
        for step in [Step::Up, Step::Down, Step::Previous, Step::Next] {
            assert!(from_in(&Cycle, 0, step).node.is_some());
        }
        assert!(Cycle.window(&0) <= 1);
    }

    // 0 is the window, holding 2 (clipped off-screen, with its child 4), then 1, then 3, then 6 (clipped off-screen).
    // 3 holds 9 (zero-area wrapper), which holds visible 8.
    struct Scrolled;

    impl Tree for Scrolled {
        type Node = u8;

        fn at(&self, _: Point) -> Option<u8> {
            None
        }

        fn parent(&self, node: &u8) -> Option<u8> {
            match node {
                1..=3 | 6 => Some(0),
                4 => Some(2),
                9 => Some(3),
                8 => Some(9),
                _ => None,
            }
        }

        fn children(&self, node: &u8) -> Vec<u8> {
            match node {
                0 => vec![2, 1, 3, 6],
                2 => vec![4],
                3 => vec![9],
                9 => vec![8],
                _ => vec![],
            }
        }

        fn bounds(&self, node: &u8) -> Bounds {
            match node {
                0 => Bounds::Visible(frame(0., 0., 300., 100.)),
                1 => Bounds::Visible(frame(0., 0., 100., 100.)),
                3 => Bounds::Visible(frame(200., 0., 100., 100.)),
                8 => Bounds::Visible(frame(210., 10., 20., 20.)),
                2 | 4 | 6 => Bounds::Clipped,
                _ => Bounds::Empty,
            }
        }

        fn frame(&self, node: &u8) -> Option<Frame> {
            match self.bounds(node) {
                Bounds::Visible(frame) => Some(frame),
                Bounds::Empty | Bounds::Clipped => None,
            }
        }

        fn label(&self, node: &u8) -> String {
            node.to_string()
        }
    }

    #[test]
    fn siblings_skip_nodes_scrolled_off_without_opening_them() {
        let counting = Counting::new(&Scrolled);
        assert_eq!(from_in(&counting, 1, Step::Next).node, Some(3));
        assert_eq!(Counting::<Scrolled>::count(&counting.children, &2), 0);
        assert_eq!(Counting::<Scrolled>::count(&counting.children, &6), 0);
        assert_eq!(from_in(&Scrolled, 3, Step::Next).node, Some(3));
        assert_eq!(from_in(&Scrolled, 3, Step::Previous).node, Some(1));
        assert_eq!(from_in(&Scrolled, 1, Step::Previous).node, Some(1));
    }

    #[test]
    fn climbing_and_descending_skip_nodes_scrolled_off() {
        let counting = Counting::new(&Scrolled);
        assert_eq!(from_in(&counting, 0, Step::Down).node, Some(1));
        assert_eq!(Counting::<Scrolled>::count(&counting.children, &2), 0);
        assert_eq!(from_in(&Scrolled, 8, Step::Up).node, Some(3));
        assert_eq!(from_in(&Scrolled, 3, Step::Down).node, Some(8));
    }
}
