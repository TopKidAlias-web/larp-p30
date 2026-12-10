//! What the graphics card is given per frame that is not a draw's own work:
//! list by list state, barriers, lists and calls. Counted always and said
//! at info behind each frame line (`card work per frame`):
//! what a change of this would leave out, and whether one that is on does.
//!
//! The draw path counts in the draw state ([`Tally`], plain numbers, given
//! to the totals when the list is reset or taken), the rest in the totals.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum C {
    /// Draw calls recorded, of them with no vertex or no instance, and
    /// those like the one before but for the instances, which follow on,
    /// with nothing set between.
    Draws,
    Empty,
    Alike,
    Dispatches,
    Indirect,
    Pipelines,
    Signatures,
    /// Vertex and index buffers set on the host list, and of them set to
    /// what the list had (with `LARP_DRAW_LEAN` left out).
    Vertex,
    VertexSame,
    Index,
    IndexSame,
    /// The title's target sets, and those that set what was set.
    Targets,
    TargetsSame,
    /// The title's barrier calls that reached the host (those of no entry
    /// do not); those with nothing recorded since the list's last barrier
    /// call; global barriers in them, of those any access to any from ALL
    /// to ALL; those given any access by the layer ([`crate::barriers`]);
    /// entries that order nothing (one stage's reads before the same), and
    /// calls of those alone; texture entries.
    Calls,
    CallsBackToBack,
    Globals,
    Full,
    Widened,
    ReadEntries,
    ReadCalls,
    Textures,
    /// The layer's own waits: around copies, the title's pipeline syncs
    /// (a full one each), clamps; preludes (a barrier each side of the
    /// copies); twin copies each way.
    OwnCopy,
    OwnSync,
    OwnClamp,
    Preludes,
    Twins,
    /// The title's submissions' calls to the host queue and the lists in
    /// them; calls that ended at a value write a queue may wait for; calls
    /// of the layer's own on the same queue.
    Sends,
    Lists,
    Ends,
    OwnSends,
    /// Clears of colour, and of depth.
    Clears,
    DepthClears,
    /// Constant views of bytes on the card, off 256 bytes: copied for the
    /// list, and read in place (`LARP_CONSTANTS_IN_PLACE`).
    ConstantsCopied,
    ConstantsPlaced,
    /// Global barriers of any access between named stages
    /// (`LARP_BARRIER_ANY_FULL`); viewports set anew; mesh dispatches and
    /// their groups.
    AnyToAny,
    Viewports,
    Mesh,
    Groups,
}
const N: usize = C::Groups as usize + 1;

static TOTAL: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

pub(crate) fn add(what: C, by: u64) {
    TOTAL[what as usize].fetch_add(by, Relaxed);
}

/// One draw state's counts.
pub(crate) struct Tally {
    counts: [u32; N],
    /// The draw before, as vertices or indices, first, base and the
    /// instance after its last; none where something was set since.
    last: Option<(bool, u32, u32, i32, u32)>,
}

impl Default for Tally {
    fn default() -> Self {
        Tally { counts: [0; N], last: None }
    }
}

impl Tally {
    #[inline]
    pub(crate) fn add(&mut self, what: C) {
        self.counts[what as usize] += 1;
    }

    /// A mesh dispatch of `groups`.
    #[inline]
    pub(crate) fn mesh(&mut self, groups: u32) {
        self.add(C::Draws);
        self.add(C::Mesh);
        self.counts[C::Groups as usize] += groups;
        self.last = None;
    }

    /// The title set something on the list.
    #[inline]
    pub(crate) fn set(&mut self) {
        self.last = None;
    }

    /// A draw of `count` vertices or indices.
    #[inline]
    pub(crate) fn draw(&mut self, indexed: bool, count: u32, instances: u32, first: u32, base: i32, instance: u32) {
        self.add(C::Draws);
        if count == 0 || instances == 0 {
            self.add(C::Empty);
        }
        if self.last == Some((indexed, count, first, base, instance)) {
            self.add(C::Alike);
        }
        self.last = Some((indexed, count, first, base, instance.wrapping_add(instances)));
    }

    /// The counts go to the totals.
    pub(crate) fn give(&mut self) {
        self.last = None;
        if self.counts[C::Draws as usize] == 0 && self.counts.iter().all(|&n| n == 0) {
            return;
        }
        for (total, mine) in TOTAL.iter().zip(&mut self.counts) {
            if *mine != 0 {
                total.fetch_add(u64::from(std::mem::take(mine)), Relaxed);
            }
        }
    }
}

/// Behind a frame line, with the frames since the last.
pub(crate) fn line(frames: f64) {
    let v: [f64; N] = std::array::from_fn(|i| TOTAL[i].swap(0, Relaxed) as f64 / frames.max(1.0));
    tracing::info!("{}", text(&v));
}

fn text(v: &[f64; N]) -> String {
    let n = |c: C| v[c as usize];
    format!(
        "card work per frame: {:.0} draws ({:.1} of nothing, {:.1} the next instances of the one before), {:.0} \
         dispatches, {:.0} indirect; set: {:.0} pipelines, {:.0} root signatures, {:.0} vertex buffers ({:.0} as they \
         were), {:.0} index buffers ({:.0} as they were), {:.0} targets ({:.0} as they were); barrier calls {:.0} \
         ({:.0} straight after another), {:.0} globals ({:.1} all to all, {:.1} widened), {:.0} textures; reads to the \
         same reads {:.0}, {:.0} calls of those alone; ours: {:.1} around copies, {:.1} pipeline \
         syncs, {:.1} clamps, {:.1} preludes, {:.1} twins; sent: {:.1} calls of {:.0} lists, {:.1} ended at a write, \
         {:.1} calls of our own; clears {:.1} colour, {:.1} depth; constants on the \
         card off 256 bytes: {:.1} copied, {:.1} read in place; {:.0} globals of any access \
         between named stages; {:.0} viewports; {:.0} mesh dispatches of {:.0} groups",
        n(C::Draws),
        n(C::Empty),
        n(C::Alike),
        n(C::Dispatches),
        n(C::Indirect),
        n(C::Pipelines),
        n(C::Signatures),
        n(C::Vertex),
        n(C::VertexSame),
        n(C::Index),
        n(C::IndexSame),
        n(C::Targets),
        n(C::TargetsSame),
        n(C::Calls),
        n(C::CallsBackToBack),
        n(C::Globals),
        n(C::Full),
        n(C::Widened),
        n(C::Textures),
        n(C::ReadEntries),
        n(C::ReadCalls),
        n(C::OwnCopy),
        n(C::OwnSync),
        n(C::OwnClamp),
        n(C::Preludes),
        n(C::Twins),
        n(C::Sends),
        n(C::Lists),
        n(C::Ends),
        n(C::OwnSends),
        n(C::Clears),
        n(C::DepthClears),
        n(C::ConstantsCopied),
        n(C::ConstantsPlaced),
        n(C::AnyToAny),
        n(C::Viewports),
        n(C::Mesh),
        n(C::Groups),
    )
}

#[cfg(test)]
mod tests {
    use super::{C, Tally};

    #[test]
    fn a_draw_of_the_next_instances_is_alike_until_something_is_set() {
        let mut t = Tally::default();
        t.draw(true, 36, 4, 12, 7, 0);
        t.draw(true, 36, 2, 12, 7, 4);
        assert_eq!(t.counts[C::Alike as usize], 1);
        t.set();
        t.draw(true, 36, 2, 12, 7, 6);
        t.draw(true, 36, 2, 12, 8, 8);
        t.draw(false, 36, 2, 12, 8, 10);
        t.draw(false, 0, 2, 12, 8, 12);
        assert_eq!((t.counts[C::Alike as usize], t.counts[C::Draws as usize], t.counts[C::Empty as usize]), (1, 6, 1));
        t.give();
        assert!(t.counts.iter().all(|&n| n == 0));
    }
}
