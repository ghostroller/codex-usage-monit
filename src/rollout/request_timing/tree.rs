//! Sum eligible output across linked local agents over their covered wall time.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use crate::domain::{AgentInteraction, AgentInteractionKind, EstimatedOutputSpeed, Provenance};

use super::super::{TurnBuilder, TurnCausalityEvidence};
use super::{RequestWindow, Sample, ThreadBuilder, TurnKey};

pub(super) fn local_parents<'a>(
    threads: &'a HashMap<String, ThreadBuilder>,
    interactions: &'a [AgentInteraction],
) -> HashMap<&'a str, &'a str> {
    let mut parents = threads
        .iter()
        .filter_map(|(id, child)| {
            // The rollout parser only records a metadata parent for subagent
            // sessions. A regular fork alone does not establish this edge.
            let parent = child.parent_thread_id.as_deref()?;
            threads
                .contains_key(parent)
                .then_some((id.as_str(), parent))
        })
        .collect::<HashMap<_, _>>();
    for interaction in interactions {
        if interaction.kind == AgentInteractionKind::SpawnStarted
            && interaction.provenance == Provenance::LocalExact
            && threads.contains_key(&interaction.child_thread_id)
            && threads.contains_key(&interaction.parent_thread_id)
        {
            parents
                .entry(&interaction.child_thread_id)
                .or_insert(&interaction.parent_thread_id);
        }
    }
    // Each child has at most one parent. Remove every edge within a cycle,
    // preserving valid children attached to its members.
    let mut visited = HashSet::new();
    let mut path = Vec::new();
    for thread in threads.keys() {
        let mut current = thread.as_str();
        while let Some(&parent) = parents.get(current) {
            if !visited.insert(current) {
                if let Some(start) = path.iter().position(|&node| node == current) {
                    for node in &path[start..] {
                        parents.remove(node);
                    }
                }
                break;
            }
            path.push(current);
            current = parent;
        }
        path.clear();
    }
    parents
}

pub(super) fn aggregate_sessions(
    parents: &HashMap<&str, &str>,
    samples_by_thread: &HashMap<&str, Vec<Sample>>,
) -> HashMap<String, EstimatedOutputSpeed> {
    let mut children = HashMap::<&str, Vec<&str>>::new();
    for (&child, &parent) in parents {
        children.entry(parent).or_default().push(child);
    }
    children
        .keys()
        .filter_map(|&root| {
            let speed = combined_speed(root, &children, |thread| {
                samples_by_thread.get(thread).map(Vec::as_slice)
            })?;
            Some((root.to_owned(), speed))
        })
        .collect()
}

pub(super) fn aggregate_turns(
    threads: &HashMap<String, ThreadBuilder>,
    parents: &HashMap<&str, &str>,
    samples_by_turn: &HashMap<TurnKey<'_>, &[Sample]>,
) -> HashMap<(String, String), EstimatedOutputSpeed> {
    let mut children = HashMap::<TurnKey<'_>, Vec<TurnKey<'_>>>::new();
    for &child in parents.keys() {
        let Some(thread) = threads.get(child) else {
            continue;
        };
        for turn in thread.turns.values() {
            let TurnCausalityEvidence::Observed(causality) = &turn.causality else {
                continue;
            };
            let Some(parent_id) = causality.parent_turn_id.as_deref() else {
                continue;
            };
            let Some((parent_thread_id, parent_turn)) =
                ancestor_turn(threads, parents, child, parent_id)
            else {
                continue;
            };
            match &parent_turn.causality {
                TurnCausalityEvidence::Conflicting => continue,
                TurnCausalityEvidence::Observed(parent)
                    if causality
                        .root_turn_id
                        .as_ref()
                        .zip(parent.root_turn_id.as_ref())
                        .is_some_and(|(child, parent)| child != parent) =>
                {
                    continue;
                }
                _ => {}
            }
            children
                .entry((parent_thread_id, parent_turn.turn_id.as_str()))
                .or_default()
                .push((child, turn.turn_id.as_str()));
        }
    }
    children
        .keys()
        .filter_map(|&root| {
            let speed =
                combined_speed(root, &children, |turn| samples_by_turn.get(&turn).copied())?;
            Some(((root.0.to_owned(), root.1.to_owned()), speed))
        })
        .collect()
}

/// Resolve a logged causal parent turn only in the child's known local ancestry.
fn ancestor_turn<'a>(
    threads: &'a HashMap<String, ThreadBuilder>,
    parents: &HashMap<&'a str, &'a str>,
    child: &'a str,
    turn_id: &str,
) -> Option<(&'a str, &'a TurnBuilder)> {
    let mut current = child;
    let mut seen = HashSet::from([child]);
    let mut result = None;
    while let Some(&ancestor) = parents.get(current) {
        if !seen.insert(ancestor) {
            return None;
        }
        if let Some(turn) = threads.get(ancestor)?.turns.get(turn_id)
            && result.replace((ancestor, turn)).is_some()
        {
            return None;
        }
        current = ancestor;
    }
    result
}

fn combined_speed<'a, K: Copy + Eq + Hash>(
    root: K,
    children: &HashMap<K, Vec<K>>,
    samples_for: impl Fn(K) -> Option<&'a [Sample]>,
) -> Option<EstimatedOutputSpeed> {
    let mut seen = HashSet::from([root]);
    let mut pending = children.get(&root)?.clone();
    let mut samples = Vec::<&Sample>::new();
    while let Some(child) = pending.pop() {
        if !seen.insert(child) {
            continue;
        }
        if let Some(child_samples) = samples_for(child) {
            samples.extend(child_samples);
        }
        if let Some(descendants) = children.get(&child) {
            pending.extend(descendants);
        }
    }
    if samples.is_empty() {
        return None;
    }
    if let Some(own_samples) = samples_for(root) {
        samples.extend(own_samples);
    }
    samples.sort_unstable_by_key(|sample| sample.window.started_at);
    let output = samples
        .iter()
        .try_fold(0_u64, |sum, sample| sum.checked_add(sample.output_tokens))?;
    let duration = covered_duration(samples.iter().map(|sample| sample.window))?;
    EstimatedOutputSpeed::new(output, duration, samples.len() as u64)
}

fn covered_duration(mut windows: impl Iterator<Item = RequestWindow>) -> Option<u64> {
    let mut range = windows.next()?;
    let mut duration = 0_u64;
    for window in windows {
        if window.started_at <= range.ended_at {
            range.ended_at = range.ended_at.max(window.ended_at);
        } else {
            duration = duration.checked_add(range.duration_ms()?)?;
            range = window;
        }
    }
    duration.checked_add(range.duration_ms()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::{Duration, UtcTimestamp};

    #[test]
    fn combined_output_speed_drops_cycle_edges_and_keeps_valid_child_samples() {
        let threads = [("a", "b"), ("b", "a"), ("child", "a"), ("self", "self")]
            .into_iter()
            .map(|(id, parent)| {
                (
                    id.to_owned(),
                    ThreadBuilder {
                        parent_thread_id: Some(parent.to_owned()),
                        ..ThreadBuilder::default()
                    },
                )
            })
            .collect();
        let parents = local_parents(&threads, &[]);
        let started_at = UtcTimestamp::from_utc(2026, 10, 2, 0, 0, 0).unwrap();
        let samples = [("a", 200), ("b", 500), ("child", 300), ("self", 400)]
            .into_iter()
            .map(|(id, output_tokens)| {
                (
                    id,
                    vec![Sample {
                        window: RequestWindow {
                            started_at,
                            ended_at: started_at + Duration::seconds(1),
                        },
                        output_tokens,
                        duration_ms: 1_000,
                    }],
                )
            })
            .collect();
        let estimates = aggregate_sessions(&parents, &samples);
        assert_eq!(parents, HashMap::from([("child", "a")]));
        assert_eq!(estimates.len(), 1);
        assert_eq!(estimates["a"].output_tokens, 500);
        assert_eq!(estimates["a"].request_count, 2);
    }
}
