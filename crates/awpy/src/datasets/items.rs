//! Track changes in each pawn's ordered weapon handles.
use super::*;
field_keys! {
    /// Field keys on a weapon serializer, resolved once per class.
    WeaponKeys(ctx: &Context, class: &str) {
        paths ITEM_FIELDS;
        let key = class_keys(ctx, class);
        owner => "m_hOwnerEntity",
        xuid_low => "m_OriginalOwnerXuidLow",
        xuid_high => "m_OriginalOwnerXuidHigh",
        dropped_time => "m_flDroppedAtTime",
        near_buy_zone => "m_bDroppedNearBuyZone",
    }
}

impl WeaponKeys {
    /// Combine the split `m_OriginalOwnerXuid{Low,High}` into a Steam id.
    fn original_owner(&self, w: &Entity) -> Option<u64> {
        let id = (u64::from(w.get_u32(self.xuid_high)) << 32) | u64::from(w.get_u32(self.xuid_low));
        (id > 0).then_some(id)
    }
}

#[derive(Default)]
pub(super) struct ItemTracker {
    slots: EntitySlots,
    inventories: HashMap<EntityId, Vec<u32>>,
    prev_money: HashMap<u64, i32>,
    weapon_keys: HashMap<i32, WeaponKeys>,
    keys: Option<SnapshotKeys>,
    current: Vec<u32>,
    out: Vec<ItemEvent>,
    pending: Vec<PendingPurchase>,
}

// Recreating a pawn at a full packet resets its inventory, just as
// delete + create does in continuous playback. The wallet is keyed by
// Steam ID and survives that reset. Only the first balance can be unknown.
struct PendingPurchase {
    row: usize,
    steamid: u64,
    balance: i32,
    pickup: bool,
}

impl ItemTracker {
    pub(super) fn observe(&mut self, ctx: &Context, has_prior: bool) {
        let Self {
            slots,
            inventories,
            prev_money,
            weapon_keys,
            keys,
            current,
            out,
            pending,
        } = self;
        for change in ctx.entities().entity_changes() {
            if change.kind == EntityChangeKind::Deleted
                && change.class_name.as_ref() == PLAYER_PAWN_CLASS
            {
                inventories.remove(&change.id());
            }
        }
        let keys = keys.get_or_insert_with(|| SnapshotKeys::resolve(ctx));

        for pawn in slots.matching(ctx, |name| name == PLAYER_PAWN_CLASS) {
            if !pawn.active || pawn.class_id != keys.pawn_class {
                continue;
            }
            let pawn_id = pawn.id();
            let count = usize::try_from(pawn.get_i64(keys.weapon_count))
                .unwrap_or_default()
                .min(keys.weapons.len());
            current.clear();
            for handle in keys.weapons[..count]
                .iter()
                .filter_map(|&k| pawn.get_handle(k))
            {
                if !current.contains(&handle) {
                    current.push(handle);
                }
            }
            let previous = inventories.entry(pawn_id).or_default();
            let steamid = keys
                .pawn
                .controller(pawn, ctx.entities())
                .and_then(|c| c.get_u64(keys.ctrl.steamid));

            // Without a Steam id we cannot classify or key money; the
            // inventory still updates so a later resolved tick diffs cleanly.
            if let Some(steamid) = steamid {
                // Money change for this player this tick (purchases spend money).
                let account = pawn
                    .get_handle(keys.pawn.controller)
                    .and_then(|h| ctx.entities().get_by_handle(h))
                    .and_then(|controller| i32::try_from(controller.get_i64(keys.ctrl.money)).ok());
                let prior = account.and_then(|money| prev_money.insert(steamid, money));
                let spent = account.zip(prior).map(|(now, old)| old - now).unwrap_or(0);

                // Money must advance even on ticks with no inventory change.
                if current == previous {
                    continue;
                }
                let actor = resolve_from_pawn(ctx, pawn, &keys.pawn, &keys.ctrl);
                let acquired = current.iter().filter(|h| !previous.contains(h));
                let released = previous.iter().filter(|h| !current.contains(h));
                let changes = acquired
                    .map(|&h| (h, true))
                    .chain(released.map(|&h| (h, false)));
                for (handle, is_acquired) in changes {
                    let Some(weapon) = ctx.entities().get_by_handle(handle) else {
                        continue;
                    };
                    let Some(info) = keys.weapon_resolver.info(weapon) else {
                        continue;
                    };
                    if info.slot == WeaponSlot::Melee {
                        continue;
                    }
                    let wk = weapon_keys
                        .entry(weapon.class_id)
                        .or_insert_with(|| WeaponKeys::resolve(ctx, &weapon.class_name));
                    let original_owner = wk.original_owner(weapon);
                    let (action, cost, near_buy_zone) = if is_acquired {
                        // Free default items (side pistols, bomb) are never
                        // bought; their grant coincides with a money reset, so
                        // gate them out of the purchase branch. A large drop is
                        // likewise a reset.
                        let buyable = !FREE_DEFAULT_ITEMS.contains(&info.name);
                        let pickup = original_owner != Some(steamid)
                            || weapon.get_f32(wk.dropped_time) > 0.0;
                        if buyable && (1..=MAX_PURCHASE_COST).contains(&spent) {
                            ("purchase", Some(spent), None)
                        } else if has_prior
                            && buyable
                            && prior.is_none()
                            && let Some(balance) = account
                        {
                            pending.push(PendingPurchase {
                                row: out.len(),
                                steamid,
                                balance,
                                pickup,
                            });
                            // Preserve its position among other items on the same tick.
                            ("pickup", None, None)
                        } else if pickup {
                            ("pickup", None, None)
                        } else {
                            continue;
                        }
                    } else {
                        // A weapon left on the ground (live, no pawn owner) is a
                        // drop; a consumed one (a thrown grenade) is not.
                        let still_held = weapon
                            .get_handle(wk.owner)
                            .and_then(|h| ctx.entities().get_by_handle(h))
                            .is_some_and(|owner| owner.class_name.contains("PlayerPawn"));
                        if still_held {
                            continue;
                        }
                        ("drop", None, Some(weapon.get_bool(wk.near_buy_zone)))
                    };
                    out.push(ItemEvent {
                        tick: ctx.tick(),
                        entity_id: Some(pawn_id.index),
                        entity_serial: Some(pawn_id.serial),
                        action: action.to_string(),
                        steamid: Some(steamid),
                        name: actor.name.clone(),
                        side: actor.side.clone(),
                        item: info.name.to_string(),
                        x: actor.x,
                        y: actor.y,
                        z: actor.z,
                        original_owner_steamid: original_owner,
                        cost,
                        near_buy_zone,
                    });
                }
            }
            std::mem::swap(previous, current);
        }
    }

    pub(super) fn merge(parts: impl Iterator<Item = Self>) -> Vec<ItemEvent> {
        let mut out = Vec::new();
        let mut balances = HashMap::<u64, i32>::new();
        for mut part in parts {
            if !part.pending.is_empty() {
                let mut pending = part.pending.into_iter().peekable();
                let mut index = 0;
                part.out.retain_mut(|row| {
                    let current = index;
                    index += 1;
                    let Some(first) = pending.next_if(|p| p.row == current) else {
                        return true;
                    };
                    if let Some(previous) = balances.get(&first.steamid) {
                        let spent = previous - first.balance;
                        if (1..=MAX_PURCHASE_COST).contains(&spent) {
                            row.action = "purchase".into();
                            row.cost = Some(spent);
                            return true;
                        }
                    }
                    first.pickup
                });
            }
            out.append(&mut part.out);
            balances.extend(part.prev_money);
        }
        out
    }
}
