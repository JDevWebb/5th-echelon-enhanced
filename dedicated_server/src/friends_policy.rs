//! Who may invite whom, for the game's own protocol as for the API: the
//! server's `[friends] mode`, and blocks. Set once at start.

use std::sync::OnceLock;

use crate::config::FriendsMode;
use crate::storage::Relation;
use crate::storage::Storage;

static MODE: OnceLock<FriendsMode> = OnceLock::new();

pub fn set_mode(mode: FriendsMode) {
    let _ = MODE.set(mode);
}

pub fn mode() -> FriendsMode {
    MODE.get().copied().unwrap_or_default()
}

/// Whether `from` may invite (or pull into a session) `to` in `mode`: never across
/// a block, and only friends in the "mutual" mode.
pub async fn may_invite(mode: FriendsMode, storage: &Storage, from: u32, to: u32) -> bool {
    if from == to {
        return true;
    }
    match storage.relation(from, to).await {
        Ok(Relation::Blocked | Relation::BlockedBy) => false,
        Ok(Relation::Friend) => true,
        Ok(_) => mode == FriendsMode::Everyone,
        Err(_) => false,
    }
}

/// [`may_invite`] from the game's (synchronous) services.
pub fn may_invite_blocking(mode: FriendsMode, storage: &Storage, from: u32, to: u32) -> bool {
    crate::storage::run(may_invite(mode, storage, from, to)).unwrap_or(false)
}

/// Whether either of two players blocked the other (from the game's services). An error
/// reading it counts as a block.
pub fn blocked_blocking(storage: &Storage, a: u32, b: u32) -> bool {
    a != b && !matches!(crate::storage::run(storage.relation(a, b)), Ok(Ok(r)) if !matches!(r, Relation::Blocked | Relation::BlockedBy))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "everyone" allows any unblocked player, "mutual" only friends; neither allows a block
    /// in either direction.
    #[test]
    fn invites_follow_the_friends_mode_and_blocks() {
        let (storage, dir) = crate::storage::tests::temp_storage("friends-policy-invites");
        let [me, friend, stranger, blocked, blocked_me] = [8_910_001, 8_910_002, 8_910_003, 8_910_004, 8_910_005];
        for (id, name) in [
            (me, "PolicyMe"),
            (friend, "PolicyFriend"),
            (stranger, "PolicyStranger"),
            (blocked, "PolicyBlocked"),
            (blocked_me, "PolicyBlockedMe"),
        ] {
            crate::storage::tests::insert_user_with_id(&storage, id, name);
        }
        crate::storage::run(storage.make_friends(me, friend)).unwrap().unwrap();
        crate::storage::run(storage.block(me, blocked)).unwrap().unwrap().unwrap();
        crate::storage::run(storage.block(blocked_me, me)).unwrap().unwrap().unwrap();

        let invites = |mode, from, to| crate::storage::run(may_invite(mode, &storage, from, to)).unwrap();
        for mode in [FriendsMode::Everyone, FriendsMode::Mutual] {
            assert!(invites(mode, me, friend), "{mode:?}: a friend");
            assert!(!invites(mode, me, blocked), "{mode:?}: blocked");
            assert!(!invites(mode, me, blocked_me), "{mode:?}: blocked by");
        }
        assert!(invites(FriendsMode::Everyone, me, stranger), "everyone: a stranger");
        assert!(!invites(FriendsMode::Mutual, me, stranger), "mutual: a stranger");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
