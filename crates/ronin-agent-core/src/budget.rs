//! Shared spending limits for an agent and its descendants.
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

/// Costs are in microcredits. Each ancestor can impose a tighter limit.
#[derive(Debug)]
pub struct CostBudget {
    cap_micro: Option<u64>,
    spent: AtomicU64,
    parent: Option<Arc<CostBudget>>,
}

impl CostBudget {
    /// Creates an independent budget, unlimited when the cap is absent.
    pub fn new(cap_micro: Option<u64>) -> Self {
        Self {
            cap_micro,
            spent: AtomicU64::new(0),
            parent: None,
        }
    }

    /// Shares the parent's remaining funds with an optional additional cap.
    pub fn child(parent: Arc<Self>, cap_micro: Option<u64>) -> Self {
        Self {
            parent: Some(parent),
            ..Self::new(cap_micro)
        }
    }

    /// Charges this budget and all ancestors without wrapping on overflow.
    pub fn add(&self, cost_micro: u64) {
        let _ = self
            .spent
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |spent| {
                Some(spent.saturating_add(cost_micro))
            });
        if let Some(parent) = &self.parent {
            parent.add(cost_micro);
        }
    }

    /// Returns the tightest remaining limit, or None for an unlimited chain.
    pub fn remaining(&self) -> Option<u64> {
        let local = self
            .cap_micro
            .map(|cap| cap.saturating_sub(self.spent.load(Ordering::Relaxed)));
        let inherited = self.parent.as_ref().and_then(|parent| parent.remaining());
        local.into_iter().chain(inherited).min()
    }

    /// Whether any limit in the chain has been reached.
    pub fn is_exhausted(&self) -> bool {
        self.remaining() == Some(0)
    }
}

#[test]
fn descendants_share_ancestor_limits() {
    let root = Arc::new(CostBudget::new(Some(20)));
    let child = Arc::new(CostBudget::child(root.clone(), Some(10)));
    let leaf = CostBudget::child(child.clone(), None);
    leaf.add(3);
    assert_eq!(root.remaining(), Some(17));
    assert_eq!(child.remaining(), Some(7));
    root.add(12);
    assert_eq!(leaf.remaining(), Some(5));
    leaf.add(6);
    assert!(child.is_exhausted());
    assert!(root.is_exhausted());
}
