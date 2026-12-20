//! Grant evaluation: deny by default, scope × privilege, revocable at once.

use serde::Serialize;

use crate::model::{CapabilityId, CapabilityRef, DeviceId, Principal, Privilege, UnixMillis};

/// What a grant covers. Rooms are not a concept in the model yet, so there is
/// no room scope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    All,
    Device(DeviceId),
    Endpoint(DeviceId, u16),
    /// Every capability of one type, e.g. every temperature measurement.
    CapabilityType(CapabilityId),
    Capability(CapabilityRef),
}

impl Scope {
    pub fn covers(&self, target: &CapabilityRef) -> bool {
        match self {
            Self::All => true,
            Self::Device(device) => *device == target.device,
            Self::Endpoint(device, endpoint) => {
                *device == target.device && *endpoint == target.endpoint
            }
            Self::CapabilityType(id) => *id == target.capability,
            Self::Capability(capability) => capability == target,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct GrantId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Grant {
    pub id: GrantId,
    pub principal: Principal,
    pub scope: Scope,
    pub privilege: Privilege,
    pub expires_at: Option<UnixMillis>,
}

/// In-memory grant store and evaluator. Every principal is evaluated the same
/// way; how user roles (owner / admin / member) relate to grants is open in the
/// design, so nothing here special-cases a role.
#[derive(Debug, Default)]
pub struct Grants {
    grants: Vec<Grant>,
    next: u64,
}

impl Grants {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn grant(
        &mut self,
        principal: Principal,
        scope: Scope,
        privilege: Privilege,
        expires_at: Option<UnixMillis>,
    ) -> GrantId {
        self.next += 1;
        let id = GrantId(self.next);
        self.grants.push(Grant {
            id,
            principal,
            scope,
            privilege,
            expires_at,
        });
        id
    }

    /// Revocation is immediate: the next evaluation no longer sees the grant.
    pub fn revoke(&mut self, id: GrantId) -> Option<Grant> {
        let index = self.grants.iter().position(|g| g.id == id)?;
        Some(self.grants.remove(index))
    }

    pub fn of(&self, principal: &Principal) -> impl Iterator<Item = &Grant> {
        self.grants
            .iter()
            .filter(move |g| g.principal == *principal)
    }

    /// Whether `principal` holds at least `needed` on `target` at `now`.
    pub fn allows(
        &self,
        principal: &Principal,
        target: &CapabilityRef,
        needed: Privilege,
        now: UnixMillis,
    ) -> bool {
        self.of(principal).any(|grant| {
            grant.privilege >= needed
                && grant.expires_at.is_none_or(|expires| now < expires)
                && grant.scope.covers(target)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEMPERATURE: CapabilityId = CapabilityId::matter(0x0402, 0x0000);
    const ON_OFF: CapabilityId = CapabilityId::matter(0x0006, 0x0000);

    fn target(device: i64, endpoint: u16, capability: CapabilityId) -> CapabilityRef {
        CapabilityRef {
            device: DeviceId(device),
            endpoint,
            capability,
        }
    }

    #[test]
    fn deny_by_default() {
        let grants = Grants::new();
        assert!(!grants.allows(
            &Principal::Agent(1),
            &target(1, 1, ON_OFF),
            Privilege::View,
            0
        ));
    }

    #[test]
    fn a_grant_covers_its_scope_and_lower_privileges_only() {
        let agent = Principal::Agent(1);
        let mut grants = Grants::new();
        grants.grant(
            agent.clone(),
            Scope::Device(DeviceId(1)),
            Privilege::Operate,
            None,
        );

        assert!(grants.allows(&agent, &target(1, 1, ON_OFF), Privilege::View, 0));
        assert!(grants.allows(&agent, &target(1, 2, ON_OFF), Privilege::Operate, 0));
        assert!(!grants.allows(&agent, &target(1, 1, ON_OFF), Privilege::Manage, 0));
        assert!(!grants.allows(&agent, &target(2, 1, ON_OFF), Privilege::View, 0));
        assert!(!grants.allows(
            &Principal::Agent(2),
            &target(1, 1, ON_OFF),
            Privilege::View,
            0
        ));
    }

    #[test]
    fn a_capability_type_grant_reaches_every_device() {
        let agent = Principal::Agent(1);
        let mut grants = Grants::new();
        grants.grant(
            agent.clone(),
            Scope::CapabilityType(TEMPERATURE),
            Privilege::View,
            None,
        );
        assert!(grants.allows(&agent, &target(9, 2, TEMPERATURE), Privilege::View, 0));
        assert!(!grants.allows(&agent, &target(9, 2, ON_OFF), Privilege::View, 0));
    }

    #[test]
    fn grants_expire_and_revocation_is_immediate() {
        let agent = Principal::Agent(1);
        let mut grants = Grants::new();
        let expiring = grants.grant(agent.clone(), Scope::All, Privilege::View, Some(1_000));
        let wanted = target(1, 1, ON_OFF);

        assert!(grants.allows(&agent, &wanted, Privilege::View, 999));
        assert!(!grants.allows(&agent, &wanted, Privilege::View, 1_000));

        let standing = grants.grant(agent.clone(), Scope::All, Privilege::View, None);
        assert!(grants.allows(&agent, &wanted, Privilege::View, 5_000));
        assert!(grants.revoke(standing).is_some());
        assert!(!grants.allows(&agent, &wanted, Privilege::View, 5_000));
        assert!(grants.revoke(expiring).is_some());
        assert!(grants.revoke(expiring).is_none());
    }
}
