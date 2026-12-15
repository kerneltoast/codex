//! Combine owned receipts for display, never for persistence or model input

use codex_protocol::ApiCostTree;
use codex_protocol::ApiTokenCost;
use codex_protocol::ThreadId;
use codex_thread_store::LinkedApiCosts;
use codex_thread_store::LinkedThreadKind;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::Weak;
use tokio::sync::watch;

pub(crate) struct CostWatch(pub(crate) watch::Sender<()>);

impl Default for CostWatch {
    fn default() -> Self {
        Self(watch::channel(()).0)
    }
}

pub(crate) type CostParent = (ThreadId, LinkedThreadKind);

#[derive(Default)]
struct Node {
    parent: Option<CostParent>,
    children: Vec<ThreadId>,
    watch: Option<Weak<CostWatch>>,
    own: Option<ApiTokenCost>,
    incomplete: bool,
}

// A manager can host several unrelated trees. Attached conversations get their
// own agent runtime, so an agent runtime alone can't route updates.
#[derive(Default)]
pub(crate) struct CostIndex(Mutex<HashMap<ThreadId, Node>>);

impl CostIndex {
    pub(crate) fn register(
        &self,
        id: ThreadId,
        parent: Option<CostParent>,
        watch: &Arc<CostWatch>,
        own: Option<ApiTokenCost>,
        saved: LinkedApiCosts,
    ) {
        let mut nodes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if parent.is_none() {
            prune(&mut nodes);
        }
        let node = nodes.entry(id).or_default();
        let changed =
            node.own != own || node.incomplete != saved.incomplete || !saved.threads.is_empty();
        node.own = own;
        node.incomplete = saved.incomplete;
        if let Some(parent) = parent {
            link(&mut nodes, parent, id);
        }
        nodes.entry(id).or_default().watch = Some(Arc::downgrade(watch));

        // A child can settle and even unload while we read older receipts.
        // Never replace a published snapshot with the result of that read.
        for child in saved.threads {
            let node = nodes.entry(child.id).or_default();
            if node.watch.is_none() {
                node.own = child.cost;
                node.incomplete = child.incomplete;
            }
            link(&mut nodes, (child.parent, child.kind), child.id);
        }
        if changed {
            notify_parents(&nodes, id);
        }
    }

    pub(crate) fn publish(&self, id: ThreadId, watch: &Arc<CostWatch>, own: ApiTokenCost) {
        let mut nodes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(node) = nodes.get_mut(&id) else {
            return;
        };
        // A replaced session can finish cleanup after its successor starts
        if node
            .watch
            .as_ref()
            .is_some_and(|current| current.ptr_eq(&Arc::downgrade(watch)))
        {
            node.own = Some(own);
            notify_parents(&nodes, id);
        }
    }

    pub(crate) fn total(&self, id: ThreadId, own: Option<ApiTokenCost>) -> Option<ApiCostTree> {
        let nodes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let root = nodes.get(&id)?;
        // An old count may lack a safe turn for the restored price. Don't
        // attach a child-only subtotal to it when the thread has charges.
        if own.is_none() && root.own.is_some() {
            return None;
        }
        if root.children.is_empty() && !root.incomplete {
            return None;
        }
        let mut tree = ApiCostTree {
            total: own.unwrap_or_default(),
            ..Default::default()
        };
        tree.total.history_incomplete |= root.incomplete;
        let mut pending = root.children.clone();
        let mut linked = false;
        while let Some(child) = pending.pop() {
            let Some(node) = nodes.get(&child) else {
                tree.total.history_incomplete = true;
                continue;
            };
            pending.extend(&node.children);
            tree.total.history_incomplete |= node.incomplete;
            let Some(cost) = &node.own else {
                continue;
            };
            let group = match node.parent?.1 {
                LinkedThreadKind::Subagent => &mut tree.subagents,
                LinkedThreadKind::Review => &mut tree.reviews,
                LinkedThreadKind::Attached => &mut tree.attached,
            };
            if let Some((api, subscription)) = tree.total.include(cost) {
                linked = true;
                group.threads += 1;
                // Both combined breakdowns have already passed checked addition
                group.usd_nanos += api;
                group.equivalent_usd_nanos += subscription;
            } else {
                tree.total.history_incomplete = true;
            }
        }
        (linked || tree.total.history_incomplete && tree.total.response_count() != 0)
            .then_some(tree)
    }
}

fn link(nodes: &mut HashMap<ThreadId, Node>, edge: CostParent, child: ThreadId) {
    let (parent, _) = edge;
    if let Some(previous) = nodes.get(&child).and_then(|node| node.parent) {
        if previous != edge {
            nodes.entry(parent).or_default().incomplete = true;
        }
        return;
    }
    // Reject cycles on insertion. Each node then has at most one path to the
    // root, even if a rollout and the state database disagree.
    let mut ancestor = Some(parent);
    while let Some(id) = ancestor {
        if id == child {
            nodes.entry(parent).or_default().incomplete = true;
            return;
        }
        ancestor = nodes.get(&id).and_then(|node| node.parent).map(|p| p.0);
    }
    nodes.entry(child).or_default().parent = Some(edge);
    nodes.entry(parent).or_default().children.push(child);
}

fn notify_parents(nodes: &HashMap<ThreadId, Node>, mut child: ThreadId) {
    while let Some((parent, _)) = nodes.get(&child).and_then(|node| node.parent) {
        if let Some(watch) = nodes
            .get(&parent)
            .and_then(|node| node.watch.as_ref())
            .and_then(Weak::upgrade)
        {
            watch.0.send_replace(());
        }
        child = parent;
    }
}

// Keep unloaded children while a related session can still use their receipts.
// Starting unrelated sessions shouldn't pin old trees forever.
fn prune(nodes: &mut HashMap<ThreadId, Node>) {
    let mut keep = HashSet::new();
    let mut pending = nodes
        .iter()
        .filter(|(_, node)| {
            node.watch
                .as_ref()
                .is_some_and(|watch| watch.strong_count() != 0)
        })
        .map(|(id, _)| *id)
        .collect::<Vec<_>>();
    while let Some(id) = pending.pop() {
        if keep.insert(id)
            && let Some(node) = nodes.get(&id)
        {
            pending.extend(node.parent.map(|p| p.0));
            pending.extend(&node.children);
        }
    }
    nodes.retain(|id, _| keep.contains(id));
}
