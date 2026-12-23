//! Lifecycle events sent to developer backends, derived by diffing the stored
//! purchase state against the new snapshot. Store-agnostic on purpose: adapters
//! only report state, never events.

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::entitlements::access_until;
use crate::model::{PurchaseKind, PurchaseSnapshot, PurchaseStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventType {
    InitialPurchase,
    Renewal,
    Cancellation,
    Uncancellation,
    Expiration,
    BillingIssue,
    /// Refunded or revoked; check `purchase.status` to tell them apart.
    Refund,
    /// A refund or dispute was reversed: access is back.
    RefundReversed,
    /// Paused: no access until it resumes.
    Pause,
    /// Access is back or lasts longer without a new paid period (which is a `Renewal`):
    /// a pause ended, or the store extended a grace period.
    Resume,
    ProductChange,
    /// A purchase moved to another customer after a restore or a login.
    Transfer,
    /// The customer of a purchase logged in for the first time: a new app user id.
    Alias,
}

impl EventType {
    pub fn as_str(self) -> &'static str {
        match self {
            EventType::InitialPurchase => "initial_purchase",
            EventType::Renewal => "renewal",
            EventType::Cancellation => "cancellation",
            EventType::Uncancellation => "uncancellation",
            EventType::Expiration => "expiration",
            EventType::BillingIssue => "billing_issue",
            EventType::Refund => "refund",
            EventType::RefundReversed => "refund_reversed",
            EventType::Pause => "pause",
            EventType::Resume => "resume",
            EventType::ProductChange => "product_change",
            EventType::Transfer => "transfer",
            EventType::Alias => "alias",
        }
    }
}

impl fmt::Display for EventType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn has_access(s: PurchaseStatus) -> bool {
    matches!(
        s,
        PurchaseStatus::Active | PurchaseStatus::Cancelled | PurchaseStatus::GracePeriod
    )
}

fn billing_problem(s: PurchaseStatus) -> bool {
    matches!(
        s,
        PurchaseStatus::GracePeriod | PurchaseStatus::BillingRetry
    )
}

fn will_renew(p: &PurchaseSnapshot) -> bool {
    p.kind == PurchaseKind::Subscription && p.auto_renew && p.status != PurchaseStatus::Cancelled
}

/// Events caused by moving from `old` (stored state, if any) to `new`.
/// Call only for snapshots that are actually applied (not stale ones). `now` decides
/// whether access is back: a delayed notification may tell of access that is over.
pub fn diff_events(
    old: Option<&PurchaseSnapshot>,
    new: &PurchaseSnapshot,
    now: DateTime<Utc>,
) -> Vec<EventType> {
    let Some(old) = old else {
        // First time we see this purchase.
        let mut v = Vec::new();
        if has_access(new.status) || new.status == PurchaseStatus::BillingRetry {
            v.push(EventType::InitialPurchase);
        }
        if billing_problem(new.status) {
            v.push(EventType::BillingIssue);
        }
        return v;
    };

    if new.status.is_revoked() {
        return if old.status.is_revoked() {
            Vec::new()
        } else {
            vec![EventType::Refund]
        };
    }

    let mut v = Vec::new();
    let product_changed = old.product_id != new.product_id;
    if product_changed {
        v.push(EventType::ProductChange);
    }
    let extended = match (old.expires_at, new.expires_at) {
        (Some(o), Some(n)) => n > o,
        _ => false,
    };
    // Google extends the expiry during a grace period, without a new paid order.
    let grace_extension = new.status == PurchaseStatus::GracePeriod
        && new.store_transaction_id == old.store_transaction_id;
    let billing_issue = billing_problem(new.status) && !billing_problem(old.status);
    if extended && !product_changed && has_access(new.status) && !grace_extension {
        v.push(EventType::Renewal);
    } else if !product_changed && access_until(new, now) > access_until(old, now) {
        // Not a renewal: that would count as revenue.
        if old.status.is_revoked() {
            v.push(EventType::RefundReversed);
        } else if !(billing_issue && has_access(old.status)) {
            // A failed renewal goes on as a grace period: that is only the billing issue.
            v.push(EventType::Resume);
        }
    }
    match (will_renew(old), will_renew(new)) {
        (true, false) if new.status != PurchaseStatus::Expired => v.push(EventType::Cancellation),
        // A refund turns auto-renew off without a `Cancellation`.
        (false, true) if has_access(new.status) && !old.status.is_revoked() => {
            v.push(EventType::Uncancellation)
        }
        _ => {}
    }
    if billing_issue {
        v.push(EventType::BillingIssue);
    }
    if new.status == PurchaseStatus::Expired && old.status != PurchaseStatus::Expired {
        v.push(EventType::Expiration);
    }
    if new.status == PurchaseStatus::Paused && old.status != PurchaseStatus::Paused {
        v.push(EventType::Pause);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Store;
    use crate::testing::{at, sub};
    use EventType::*;

    /// Processed as soon as the store reports it.
    fn diff_events(old: Option<&PurchaseSnapshot>, new: &PurchaseSnapshot) -> Vec<EventType> {
        super::diff_events(old, new, new.as_of)
    }

    fn base() -> PurchaseSnapshot {
        sub(Store::AppStore, "pro_monthly", at(0), Some(at(30)))
    }

    #[test]
    fn first_sighting() {
        assert_eq!(diff_events(None, &base()), vec![InitialPurchase]);
        let mut p = base();
        p.status = PurchaseStatus::GracePeriod;
        assert_eq!(diff_events(None, &p), vec![InitialPurchase, BillingIssue]);
        p.status = PurchaseStatus::Expired;
        assert!(diff_events(None, &p).is_empty());
        p.status = PurchaseStatus::Refunded;
        assert!(diff_events(None, &p).is_empty());
    }

    #[test]
    fn renewal() {
        let mut new = base();
        new.expires_at = Some(at(60));
        new.store_transaction_id = "t2".into();
        assert_eq!(diff_events(Some(&base()), &new), vec![Renewal]);
    }

    #[test]
    fn a_grace_extension_is_no_renewal_but_the_recovery_is() {
        let mut grace = base();
        grace.status = PurchaseStatus::GracePeriod;
        grace.expires_at = Some(at(31));
        assert_eq!(diff_events(Some(&base()), &grace), vec![BillingIssue]);
        let mut longer = grace.clone();
        longer.expires_at = Some(at(33));
        assert_eq!(diff_events(Some(&grace), &longer), vec![Resume]);
        assert!(diff_events(Some(&longer), &longer).is_empty());
        // Also when it is noticed only after the old deadline.
        longer.as_of = at(32);
        assert_eq!(diff_events(Some(&grace), &longer), vec![Resume]);
        let mut paid = base();
        paid.expires_at = Some(at(60));
        assert_eq!(diff_events(Some(&longer), &paid), vec![Renewal]);
        // A renewal went unnoticed, and the payment after it failed.
        let mut later = grace.clone();
        later.store_transaction_id = "t2".into();
        later.expires_at = Some(at(60));
        assert_eq!(
            diff_events(Some(&base()), &later),
            vec![Renewal, BillingIssue]
        );
    }

    #[test]
    fn identical_snapshot_is_quiet() {
        assert!(diff_events(Some(&base()), &base()).is_empty());
    }

    #[test]
    fn cancellation_and_uncancellation() {
        let mut cancelled = base();
        cancelled.auto_renew = false;
        cancelled.status = PurchaseStatus::Cancelled;
        assert_eq!(diff_events(Some(&base()), &cancelled), vec![Cancellation]);
        assert_eq!(diff_events(Some(&cancelled), &base()), vec![Uncancellation]);
        // auto_renew flag alone is enough.
        let mut off = base();
        off.auto_renew = false;
        assert_eq!(diff_events(Some(&base()), &off), vec![Cancellation]);
    }

    #[test]
    fn expiration() {
        let mut expired = base();
        expired.status = PurchaseStatus::Expired;
        expired.auto_renew = false;
        assert_eq!(diff_events(Some(&base()), &expired), vec![Expiration]);
        assert!(diff_events(Some(&expired), &expired).is_empty());
    }

    #[test]
    fn billing_issue_and_recovery() {
        let mut grace = base();
        grace.status = PurchaseStatus::GracePeriod;
        assert_eq!(diff_events(Some(&base()), &grace), vec![BillingIssue]);
        let mut retry = grace.clone();
        retry.status = PurchaseStatus::BillingRetry;
        assert!(diff_events(Some(&grace), &retry).is_empty());
        let mut recovered = base();
        recovered.expires_at = Some(at(60));
        assert_eq!(diff_events(Some(&retry), &recovered), vec![Renewal]);
    }

    #[test]
    fn refund() {
        let mut refunded = base();
        refunded.status = PurchaseStatus::Refunded;
        assert_eq!(diff_events(Some(&base()), &refunded), vec![Refund]);
        assert!(diff_events(Some(&refunded), &refunded).is_empty());
        let mut revoked = base();
        revoked.status = PurchaseStatus::Revoked;
        assert_eq!(diff_events(Some(&base()), &revoked), vec![Refund]);
    }

    #[test]
    fn refund_reversal() {
        for status in [PurchaseStatus::Refunded, PurchaseStatus::Revoked] {
            for auto_renew in [true, false] {
                let mut refunded = base();
                refunded.status = status;
                refunded.auto_renew = auto_renew;
                assert_eq!(diff_events(Some(&refunded), &base()), vec![RefundReversed]);
                // A later period was paid instead.
                let mut renewed = base();
                renewed.expires_at = Some(at(60));
                assert_eq!(diff_events(Some(&refunded), &renewed), vec![Renewal]);
            }
        }
        let mut lifetime = base();
        lifetime.kind = PurchaseKind::OneTime;
        lifetime.expires_at = None;
        lifetime.auto_renew = false;
        let mut refunded = lifetime.clone();
        refunded.status = PurchaseStatus::Refunded;
        assert_eq!(
            diff_events(Some(&refunded), &lifetime),
            vec![RefundReversed]
        );
    }

    #[test]
    fn pause_and_resume() {
        let mut paused = base();
        paused.status = PurchaseStatus::Paused;
        assert_eq!(diff_events(Some(&base()), &paused), vec![Pause]);
        assert!(diff_events(Some(&paused), &paused).is_empty());
        assert_eq!(diff_events(Some(&paused), &base()), vec![Resume]);
        // A new period was paid.
        let mut renewed = base();
        renewed.expires_at = Some(at(60));
        assert_eq!(diff_events(Some(&paused), &renewed), vec![Renewal]);
    }

    #[test]
    fn access_that_is_over_does_not_come_back() {
        for status in [
            PurchaseStatus::Paused,
            PurchaseStatus::Refunded,
            PurchaseStatus::Expired,
        ] {
            let mut old = base();
            old.status = status;
            let mut new = base();
            new.as_of = at(31);
            assert!(diff_events(Some(&old), &new).is_empty(), "{status:?}");
        }
    }

    #[test]
    fn a_failed_payment_after_the_period_is_only_a_billing_issue() {
        let mut grace = base();
        grace.status = PurchaseStatus::GracePeriod;
        grace.grace_period_expires_at = Some(at(37));
        grace.as_of = at(31);
        assert_eq!(diff_events(Some(&base()), &grace), vec![BillingIssue]);
    }

    #[test]
    fn buying_another_plan_is_only_a_product_change() {
        for status in [
            PurchaseStatus::Refunded,
            PurchaseStatus::Paused,
            PurchaseStatus::Expired,
        ] {
            let mut old = base();
            old.status = status;
            // Also when the new plan ends before the old one would have.
            for days in [20, 365] {
                let mut other = base();
                other.product_id = "other_plan".into();
                other.store_transaction_id = "t2".into();
                other.expires_at = Some(at(days));
                assert_eq!(diff_events(Some(&old), &other), vec![ProductChange]);
            }
        }
    }

    /// No status change may give or take access silently.
    #[test]
    fn every_change_of_access_is_announced() {
        use PurchaseStatus::*;
        let all = [
            Active,
            Cancelled,
            GracePeriod,
            BillingRetry,
            Paused,
            Expired,
            Refunded,
            Revoked,
        ];
        for (from, to) in all.iter().flat_map(|f| all.iter().map(move |t| (*f, *t))) {
            for auto_renew in [(true, true), (true, false), (false, true), (false, false)] {
                let (mut old, mut new) = (base(), base());
                (old.status, new.status) = (from, to);
                (old.auto_renew, new.auto_renew) = auto_renew;
                let events = diff_events(Some(&old), &new);
                match (has_access(from), has_access(to)) {
                    // The end of the grace period was part of the first `billing_issue`.
                    (true, false) if (from, to) == (GracePeriod, BillingRetry) => {}
                    (true, false) => assert!(
                        events.iter().any(|e| matches!(
                            e,
                            Pause | Expiration | Refund | EventType::BillingIssue
                        )),
                        "{from:?} -> {to:?}: {events:?}"
                    ),
                    (false, true) => assert!(
                        events.iter().any(|e| matches!(e, Resume | RefundReversed)),
                        "{from:?} -> {to:?}: {events:?}"
                    ),
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn product_change() {
        let mut upgraded = base();
        upgraded.product_id = "pro_yearly".into();
        upgraded.expires_at = Some(at(365));
        assert_eq!(diff_events(Some(&base()), &upgraded), vec![ProductChange]);
    }

    #[test]
    fn serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&BillingIssue).unwrap(),
            "\"billing_issue\""
        );
        assert_eq!(BillingIssue.as_str(), "billing_issue");
    }
}
