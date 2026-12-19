//! Port of `provider-history-order.ts`: imported provider turns may predate local
//! ones even though they were discovered later.

use std::collections::HashMap;

use egoista_contracts::DomainEvent;

use super::HistoryEntry;

fn group_turn_id(event: &DomainEvent) -> Option<&str> {
    match event {
        DomainEvent::TurnStarted { turn } => Some(&turn.id),
        DomainEvent::ItemStarted { item } | DomainEvent::ItemCompleted { item } => Some(&item.turn_id),
        DomainEvent::ItemDelta { turn_id, .. }
        | DomainEvent::TurnCompleted { turn_id, .. }
        | DomainEvent::PlanUpdated { turn_id, .. }
        | DomainEvent::DiffUpdated { turn_id, .. } => Some(turn_id),
        _ => None,
    }
}

/// Display order: leading thread-level rows, then each turn's rows grouped and
/// sorted by when the turn started. The tail keeps the highest sequence, which
/// stays the durable watermark even when display order differs.
pub fn order_provider_history(entries: Vec<HistoryEntry>) -> Vec<HistoryEntry> {
    let imported = entries.iter().any(|entry| {
        matches!(&*entry.event, DomainEvent::TurnStarted { turn } if turn.id.starts_with("import:"))
    });
    if !imported {
        return entries;
    }
    let max_seq = entries.iter().map(|entry| entry.seq).fold(0, i64::max);
    let mut leading = Vec::new();
    let mut groups: Vec<(f64, Vec<HistoryEntry>)> = Vec::new();
    let mut group_index: HashMap<String, usize> = HashMap::new();
    let mut current: Option<String> = None;
    for entry in entries {
        if let Some(id) = group_turn_id(&entry.event).filter(|id| !id.is_empty())
            && current.as_deref() != Some(id) {
                current = Some(id.to_owned());
            }
        let Some(turn) = current.as_ref().filter(|_| !matches!(&*entry.event, DomainEvent::ThreadStarted { .. }))
        else {
            leading.push(entry);
            continue;
        };
        let index = *group_index.entry(turn.clone()).or_insert_with(|| {
            groups.push((f64::MAX, Vec::new()));
            groups.len() - 1
        });
        let group = &mut groups[index];
        match &*entry.event {
            DomainEvent::TurnStarted { turn } => group.0 = turn.created_at,
            DomainEvent::ItemStarted { item } | DomainEvent::ItemCompleted { item } if group.0 == f64::MAX => {
                group.0 = item.created_at;
            }
            _ => {}
        }
        group.1.push(entry);
    }
    // Stable: turns that started at the same time keep their log order.
    groups.sort_by(|left, right| left.0.total_cmp(&right.0));
    let mut result = leading;
    for (_, group) in groups {
        result.extend(group);
    }
    if let Some(last) = result.last_mut() {
        last.seq = max_seq;
    }
    result
}
