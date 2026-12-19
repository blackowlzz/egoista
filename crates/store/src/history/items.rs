//! Port of `side-chat.ts#projectHistoryItems`: the final state of every item a
//! log names, in first-seen order.

use std::collections::HashMap;

use egoista_contracts::{DomainEvent, Item, ItemRole, ItemStatus, ItemType};

use super::HistoryEntry;

fn has_text(item: &Item) -> bool {
    item.text.as_deref().is_some_and(|text| !text.is_empty())
}

fn synthesized(id: String, turn_id: String, item_type: ItemType, status: ItemStatus, text: String) -> Item {
    Item {
        attachments: Vec::new(),
        command: None,
        created_at: 0.0,
        duration_ms: None,
        exit_code: None,
        id,
        lines_added: None,
        lines_removed: None,
        notice: None,
        path: None,
        phase: None,
        role: (item_type == ItemType::Message).then_some(ItemRole::Assistant),
        status,
        subagent: None,
        text: Some(text),
        turn_id,
        type_: item_type,
    }
}

/// Streamed text stays as one growing buffer per item until an item boundary or
/// the final projection: copying the accumulated string into a new item per
/// delta would make a long answer cost the square of its length.
pub fn project_history_items(history: &[HistoryEntry]) -> Vec<Item> {
    if let Some(items) = project_already_final_items(history) {
        return items;
    }
    let mut order: Vec<String> = Vec::new();
    let mut items: HashMap<String, Item> = HashMap::new();
    let mut text_parts: HashMap<String, String> = HashMap::new();

    let projected_text = |id: &str, item: &Item, parts: &HashMap<String, String>| -> Option<String> {
        parts.get(id).cloned().or_else(|| item.text.clone())
    };

    for entry in history {
        match &*entry.event {
            DomainEvent::ItemStarted { item } => {
                match items.get(&item.id) {
                    None => {
                        order.push(item.id.clone());
                        items.insert(item.id.clone(), item.clone());
                    }
                    Some(existing) if existing.status == ItemStatus::Started || existing.turn_id.is_empty() => {
                        let existing_text = if has_text(item) {
                            None
                        } else {
                            projected_text(&item.id, existing, &text_parts)
                        };
                        let mut next = item.clone();
                        if !has_text(item)
                            && let Some(text) = existing_text.filter(|text| !text.is_empty()) {
                                next.text = Some(text);
                            }
                        items.insert(item.id.clone(), next);
                    }
                    Some(_) => {}
                }
                text_parts.remove(&item.id);
            }
            DomainEvent::ItemDelta { item_id, text_delta, turn_id } => match items.get(item_id) {
                Some(current) if current.status == ItemStatus::Started => {
                    let current_text = current.text.clone().unwrap_or_default();
                    text_parts.entry(item_id.clone()).or_insert(current_text).push_str(text_delta);
                }
                None => {
                    order.push(item_id.clone());
                    items.insert(
                        item_id.clone(),
                        synthesized(
                            item_id.clone(),
                            turn_id.clone(),
                            ItemType::Message,
                            ItemStatus::Started,
                            String::new(),
                        ),
                    );
                    text_parts.insert(item_id.clone(), text_delta.clone());
                }
                Some(_) => {}
            },
            DomainEvent::ItemCompleted { item } => {
                let existing = items.get(&item.id);
                if existing.is_none() {
                    order.push(item.id.clone());
                }
                let mut next = item.clone();
                if !has_text(item)
                    && let Some(existing) = existing {
                        next.text = projected_text(&item.id, existing, &text_parts);
                    }
                items.insert(item.id.clone(), next);
                text_parts.remove(&item.id);
            }
            DomainEvent::ThreadError { message, .. } => {
                let id = format!("thread-error:{}", order.len());
                order.push(id.clone());
                let mut item = synthesized(
                    id.clone(),
                    String::new(),
                    ItemType::Error,
                    ItemStatus::Completed,
                    message.clone(),
                );
                item.role = None;
                items.insert(id, item);
            }
            _ => {}
        }
    }

    order
        .into_iter()
        .filter_map(|id| {
            let mut item = items.remove(&id)?;
            if let Some(parts) = text_parts.remove(&id) {
                item.text = Some(parts);
            }
            Some(item)
        })
        .collect()
}

fn project_already_final_items(history: &[HistoryEntry]) -> Option<Vec<Item>> {
    let mut ids = std::collections::HashSet::new();
    let mut items = Vec::new();
    for entry in history {
        match &*entry.event {
            DomainEvent::ItemDelta { .. } | DomainEvent::ThreadError { .. } => return None,
            DomainEvent::ItemStarted { item } | DomainEvent::ItemCompleted { item } => {
                if !ids.insert(item.id.as_str()) {
                    return None;
                }
                items.push(item.clone());
            }
            _ => {}
        }
    }
    Some(items)
}
