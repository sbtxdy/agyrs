//! Deterministic Personalized PageRank over the static import graph for `repo_map`.

use crate::dep_graph::FullDepGraphSnapshot;
use std::collections::{BTreeSet, HashMap};

pub(crate) const DAMPING: f64 = 0.85;
pub(crate) const MAX_ITERS: usize = 30;
pub(crate) const TOLERANCE: f64 = 1e-6;
pub(crate) const FOCUS_TELEPORT_WEIGHT: f64 = 0.85;
pub(crate) const UNIFORM_TELEPORT_WEIGHT: f64 = 0.15;
pub(crate) const FOCUS_REVERSE_EDGE_WEIGHT: f64 = 0.40;

#[derive(Debug, Clone)]
pub(crate) struct RankedNode {
    pub rel_path: String,
    pub score: f64,
    pub in_degree: usize,
    pub out_degree: usize,
    pub is_seed: bool,
}

pub(crate) fn rank_files_pagerank(
    snapshot: &FullDepGraphSnapshot,
    seeds: &BTreeSet<String>,
    eligible: &BTreeSet<String>,
) -> Vec<RankedNode> {
    if snapshot.all_files.is_empty() || eligible.is_empty() {
        return Vec::new();
    }

    let mut nodes: Vec<String> = snapshot.all_files.clone();
    nodes.sort();
    nodes.dedup();
    let n = nodes.len();
    let idx_map: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(idx, p)| (p.as_str(), idx))
        .collect();

    let valid_seed_indices: Vec<usize> = seeds
        .iter()
        .filter_map(|s| idx_map.get(s.as_str()).copied())
        .collect();
    let focus_mode = !valid_seed_indices.is_empty();

    let mut outgoing: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];
    let mut weight_totals = vec![0.0f64; n];
    let mut in_degrees = vec![0usize; n];
    let mut out_degrees = vec![0usize; n];

    for (u_idx, path) in nodes.iter().enumerate() {
        let mut edge_weights: HashMap<usize, f64> = HashMap::new();
        if let Some(fwd) = snapshot.forward_edges.get(path) {
            out_degrees[u_idx] = fwd.len();
            for dst in fwd {
                if let Some(&v_idx) = idx_map.get(dst.as_str())
                    && v_idx != u_idx
                {
                    *edge_weights.entry(v_idx).or_insert(0.0) += 1.0;
                }
            }
        }
        if let Some(rev) = snapshot.reverse_edges.get(path) {
            in_degrees[u_idx] = rev.len();
            if focus_mode {
                for dst in rev {
                    if let Some(&v_idx) = idx_map.get(dst.as_str())
                        && v_idx != u_idx
                    {
                        *edge_weights.entry(v_idx).or_insert(0.0) += FOCUS_REVERSE_EDGE_WEIGHT;
                    }
                }
            }
        }
        let mut edges: Vec<(usize, f64)> = edge_weights.into_iter().collect();
        edges.sort_by_key(|(v, _)| *v);
        let sum_w: f64 = edges.iter().map(|(_, w)| *w).sum();
        weight_totals[u_idx] = sum_w;
        outgoing[u_idx] = edges;
    }

    let n_f64 = n as f64;
    let mut teleport = vec![0.0f64; n];
    if focus_mode {
        let seed_mass = FOCUS_TELEPORT_WEIGHT / (valid_seed_indices.len() as f64);
        let uni_mass = UNIFORM_TELEPORT_WEIGHT / n_f64;
        for val in &mut teleport {
            *val = uni_mass;
        }
        for &s_idx in &valid_seed_indices {
            teleport[s_idx] += seed_mass;
        }
    } else {
        let uni_mass = 1.0 / n_f64;
        for val in &mut teleport {
            *val = uni_mass;
        }
    }

    let mut rank = teleport.clone();
    let mut next = vec![0.0f64; n];

    for _ in 0..MAX_ITERS {
        next.fill(0.0);
        let mut dangling_sum = 0.0f64;
        for u in 0..n {
            let r = rank[u];
            if r == 0.0 {
                continue;
            }
            let total_w = weight_totals[u];
            if total_w <= 0.0 {
                dangling_sum += r;
            } else {
                let scale = DAMPING * r / total_w;
                for &(v, w) in &outgoing[u] {
                    next[v] += scale * w;
                }
            }
        }

        let jump_mass = (1.0 - DAMPING) + (DAMPING * dangling_sum);
        let mut l1_diff = 0.0f64;
        for i in 0..n {
            next[i] += jump_mass * teleport[i];
            l1_diff += (next[i] - rank[i]).abs();
        }
        std::mem::swap(&mut rank, &mut next);
        if l1_diff < TOLERANCE {
            break;
        }
    }

    let seed_set: BTreeSet<usize> = valid_seed_indices.into_iter().collect();
    let mut out: Vec<RankedNode> = nodes
        .into_iter()
        .enumerate()
        .filter(|(_, p)| eligible.contains(p))
        .map(|(idx, rel_path)| RankedNode {
            rel_path,
            score: rank[idx],
            in_degree: in_degrees[idx],
            out_degree: out_degrees[idx],
            is_seed: seed_set.contains(&idx),
        })
        .collect();

    out.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.in_degree.cmp(&a.in_degree))
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    out
}
