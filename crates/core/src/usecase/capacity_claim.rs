//! 説明されない capacity claim を解放してよい唯一の条件。
//!
//! daemon の hydrate と `usagi clean` は同じ leak を別の場所から回収する。条件を
//! それぞれが書くと片方だけが緩み、生存 child に対する二重 spawn か、回収されない
//! slot のどちらかになるため、判定はこの 1 関数だけが持つ。両者は 3 つの document
//! （allocator・owner shard・generation registry）から [`CapacityClaimFacts`] を
//! 組み立て、[`CapacityClaimFacts::disposition`] の答えにだけ従う。
//!
//! 仕様の正本は `document/05-daemon.md` の「説明されない claim の回収」である。

/// What the generation registry proves about the generation that owns a claim.
///
/// Only the first two standings prove the owner can never act again. Everything
/// else is uncertainty, and uncertainty keeps the claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimOwnerStanding {
    /// The registry was read and does not list the owner at all.
    Unlisted,
    /// The registry lists the owner as retired, and the OS proves the exact
    /// process it recorded is gone.
    RetiredGone,
    /// The registry lists the owner as retired, but its recorded process is not
    /// proved gone. Another process may have retired the entry while the owner
    /// was still finishing a launch.
    RetiredUnproven,
    /// The registry lists the owner as standby, active, or draining. It may be
    /// running, and mid-launch between its claim and its shard entry.
    Registered,
    /// The registry could not be read, so nothing about the owner is known.
    Unknown,
}

/// The facts one capacity-holding claim is judged by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapacityClaimFacts {
    /// Whether any retained owner shard still mentions the resource. A backed
    /// claim is ordinary durable state with its own release path.
    pub backed: bool,
    /// Whether the claim's launch outcome is not a known, non-ambiguous one. An
    /// ambiguous final means a child may exist and the platform cannot say.
    pub ambiguous: bool,
    pub owner: ClaimOwnerStanding,
}

/// Why a claim may be released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseReason {
    /// The registry no longer lists the owner.
    OwnerUnlisted,
    /// The registry lists the owner as retired and its process is proved gone.
    OwnerRetired,
}

/// Why a claim keeps its slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepReason {
    /// An owner shard accounts for the resource.
    Backed,
    /// The owner is a registered, non-retired generation.
    OwnerRegistered,
    /// The registry could not be read.
    RegistryUnknown,
    /// The owner is retired but its process is not proved gone.
    OwnerProcessUnproven,
    /// The launch outcome is ambiguous: a child may still be running.
    AmbiguousOutcome,
}

impl KeepReason {
    /// Whether a kept claim is still something nothing will ever release on its
    /// own, as opposed to ordinary state with a live release path.
    ///
    /// These are the claims worth telling an operator about: they hold a slot,
    /// no owner shard explains them, and the registry does not describe a
    /// running owner — yet releasing them cannot be proved safe.
    #[must_use]
    pub const fn is_unresolved_leftover(self) -> bool {
        matches!(self, Self::OwnerProcessUnproven | Self::AmbiguousOutcome)
    }
}

/// The verdict for one claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimDisposition {
    Release(ReleaseReason),
    Keep(KeepReason),
}

impl CapacityClaimFacts {
    /// The single release condition.
    ///
    /// A claim is released only when **all** of these hold:
    ///
    /// 1. no retained shard accounts for the resource, so no exit can ever be
    ///    published for it;
    /// 2. the owner can never act again — the registry does not list it, or
    ///    lists it as retired with its recorded process proved gone;
    /// 3. its launch outcome is not ambiguous.
    ///
    /// The checks are ordered so the reported reason names the most ordinary
    /// explanation first: a backed claim of a running owner is "backed", not
    /// "ambiguous".
    #[must_use]
    pub const fn disposition(self) -> ClaimDisposition {
        if self.backed {
            return ClaimDisposition::Keep(KeepReason::Backed);
        }
        let reason = match self.owner {
            ClaimOwnerStanding::Registered => {
                return ClaimDisposition::Keep(KeepReason::OwnerRegistered);
            }
            ClaimOwnerStanding::Unknown => {
                return ClaimDisposition::Keep(KeepReason::RegistryUnknown);
            }
            ClaimOwnerStanding::RetiredUnproven => {
                return ClaimDisposition::Keep(KeepReason::OwnerProcessUnproven);
            }
            ClaimOwnerStanding::Unlisted => ReleaseReason::OwnerUnlisted,
            ClaimOwnerStanding::RetiredGone => ReleaseReason::OwnerRetired,
        };
        if self.ambiguous {
            return ClaimDisposition::Keep(KeepReason::AmbiguousOutcome);
        }
        ClaimDisposition::Release(reason)
    }

    /// The reason this claim may be released, when it may.
    #[must_use]
    pub const fn release_reason(self) -> Option<ReleaseReason> {
        match self.disposition() {
            ClaimDisposition::Release(reason) => Some(reason),
            ClaimDisposition::Keep(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(backed: bool, ambiguous: bool, owner: ClaimOwnerStanding) -> CapacityClaimFacts {
        CapacityClaimFacts {
            backed,
            ambiguous,
            owner,
        }
    }

    #[test]
    fn only_an_unbacked_unambiguous_claim_of_a_settled_owner_is_released() {
        assert_eq!(
            facts(false, false, ClaimOwnerStanding::Unlisted).disposition(),
            ClaimDisposition::Release(ReleaseReason::OwnerUnlisted)
        );
        assert_eq!(
            facts(false, false, ClaimOwnerStanding::RetiredGone).disposition(),
            ClaimDisposition::Release(ReleaseReason::OwnerRetired)
        );
        assert_eq!(
            facts(false, false, ClaimOwnerStanding::RetiredGone).release_reason(),
            Some(ReleaseReason::OwnerRetired)
        );
    }

    #[test]
    fn every_other_combination_keeps_the_claim_and_names_why() {
        let standings = [
            ClaimOwnerStanding::Unlisted,
            ClaimOwnerStanding::RetiredGone,
            ClaimOwnerStanding::RetiredUnproven,
            ClaimOwnerStanding::Registered,
            ClaimOwnerStanding::Unknown,
        ];
        // A backed claim is ordinary state whatever else is true of it.
        for owner in standings {
            for ambiguous in [false, true] {
                assert_eq!(
                    facts(true, ambiguous, owner).disposition(),
                    ClaimDisposition::Keep(KeepReason::Backed)
                );
            }
        }
        // An owner that may still act keeps its claim before the outcome is
        // even considered.
        for ambiguous in [false, true] {
            assert_eq!(
                facts(false, ambiguous, ClaimOwnerStanding::Registered).disposition(),
                ClaimDisposition::Keep(KeepReason::OwnerRegistered)
            );
            assert_eq!(
                facts(false, ambiguous, ClaimOwnerStanding::Unknown).disposition(),
                ClaimDisposition::Keep(KeepReason::RegistryUnknown)
            );
            assert_eq!(
                facts(false, ambiguous, ClaimOwnerStanding::RetiredUnproven).disposition(),
                ClaimDisposition::Keep(KeepReason::OwnerProcessUnproven)
            );
        }
        // A settled owner still keeps a claim whose child may exist.
        for owner in [
            ClaimOwnerStanding::Unlisted,
            ClaimOwnerStanding::RetiredGone,
        ] {
            assert_eq!(
                facts(false, true, owner).disposition(),
                ClaimDisposition::Keep(KeepReason::AmbiguousOutcome)
            );
            assert_eq!(facts(false, true, owner).release_reason(), None);
        }
    }

    #[test]
    fn only_claims_nothing_will_release_are_reported_as_leftovers() {
        assert!(KeepReason::AmbiguousOutcome.is_unresolved_leftover());
        assert!(KeepReason::OwnerProcessUnproven.is_unresolved_leftover());
        for ordinary in [
            KeepReason::Backed,
            KeepReason::OwnerRegistered,
            KeepReason::RegistryUnknown,
        ] {
            assert!(!ordinary.is_unresolved_leftover());
        }
    }
}
