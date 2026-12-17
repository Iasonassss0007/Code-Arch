//! Stage 6 — Cluster: deterministic Leiden-style multilevel modularity clustering
//! with an internal connectivity guarantee.

use crate::graph::CodeGraph;
use crate::inventory::Inventory;
use std::collections::VecDeque;

pub const MIN_CLUSTER_SIZE: usize = 3;
const GAMMA_LADDER: &[f64] = &[0.5, 0.8, 1.0, 1.4, 2.0, 2.8, 4.0];
const MAX_DOMAIN_SHARE: f64 = 0.40;

#[derive(Debug, Clone)]
pub struct Partition {
    pub membership: Vec<usize>,
    pub count: usize,
}

impl Partition {
    pub fn members(&self) -> Vec<Vec<usize>> {
        let mut out = vec![Vec::new(); self.count];
        for (node, &c) in self.membership.iter().enumerate() {
            if c < self.count { out[c].push(node); }
        }
        out
    }

    pub fn sizes(&self) -> Vec<usize> {
        let mut out = vec![0; self.count];
        for &c in &self.membership {
            if c < self.count { out[c] += 1; }
        }
        out
    }
}

struct WGraph {
    n: usize,
    adj: Vec<Vec<(usize, f64)>>,
    self_loops: Vec<f64>,
}

impl WGraph {
    fn degree(&self, i: usize) -> f64 {
        self.adj[i].iter().map(|(_, w)| w).sum::<f64>() + 2.0 * self.self_loops[i]
    }
    fn total(&self) -> f64 {
        self.adj.iter().flat_map(|r| r.iter().map(|(_, w)| *w)).sum::<f64>() / 2.0 + self.self_loops.iter().sum::<f64>()
    }
}

struct Rng(u64);
impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn shuffle(&mut self, v: &mut [usize]) {
        for i in (1..v.len()).rev() {
            let j = (self.next_u64() % (i as u64 + 1)) as usize;
            v.swap(i, j);
        }
    }
}

pub fn partition(g: &CodeGraph, gamma: f64, seed: u64) -> Partition {
    if g.n == 0 {
        return Partition { membership: Vec::new(), count: 0 };
    }
    let mut wg = WGraph { n: g.n, adj: g.adj.clone(), self_loops: vec![0.0; g.n] };
    let mut node_comm: Vec<usize> = (0..g.n).collect();
    let mut rng = Rng(seed | 1);
    loop {
        let mut comm: Vec<usize> = (0..wg.n).collect();
        let improved = local_move(&wg, &mut comm, gamma, &mut rng);
        let mut comm = split_disconnected(&wg, &comm);
        compact(&mut comm);
        let mut refined = refine_partition(&wg, &comm, gamma, &mut rng);
        let k = compact(&mut refined);
        for c in &mut node_comm {
            *c = refined[*c];
        }
        if !improved || k == wg.n || k <= 1 {
            return Partition { membership: node_comm, count: k.max(1) };
        }
        wg = aggregate(&wg, &refined, k);
    }
}

pub fn partition_targeting(g: &CodeGraph, target_max: usize, seed: u64) -> Partition {
    let candidates: Vec<Partition> = GAMMA_LADDER
        .iter()
        .map(|&gamma| merge_small(g, partition(g, gamma, seed), MIN_CLUSTER_SIZE))
        .collect();
    let share = |p: &Partition| p.sizes().into_iter().max().unwrap_or(0) as f64 / p.membership.len().max(1) as f64;
    let cmp_share = |a: &&Partition, b: &&Partition| share(a).partial_cmp(&share(b)).unwrap_or(std::cmp::Ordering::Equal);
    let fitting: Vec<&Partition> = candidates.iter().filter(|p| p.count <= target_max && p.count > 1).collect();
    if let Some(best) = fitting.iter().filter(|p| share(p) <= MAX_DOMAIN_SHARE).min_by(|a, b| cmp_share(a, b))
        .or_else(|| fitting.iter().min_by(|a, b| cmp_share(a, b)))
    {
        return (*best).clone();
    }
    let flattest = candidates.into_iter().min_by_key(|p| p.count).unwrap_or_else(|| partition(g, 1.0, seed));
    merge_until_at_most(g, flattest, target_max)
}

fn strongest_neighbor(g: &CodeGraph, membership: &[usize], count: usize, cluster: usize, sizes: Option<&[usize]>) -> Option<usize> {
    let mut pull = vec![0.0f64; count];
    for node in 0..g.n {
        if membership[node] != cluster { continue; }
        for &(j, w) in &g.adj[node] {
            let cj = membership[j];
            if cj != cluster { pull[cj] += w; }
        }
    }
    pull.iter()
        .enumerate()
        .filter(|&(other, _)| sizes.is_none_or(|s| s[other] > 0))
        .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
        .filter(|(_, w)| **w > 0.0)
        .map(|(c, _)| c)
}

pub fn merge_until_at_most(g: &CodeGraph, mut current: Partition, max: usize) -> Partition {
    while current.count > max {
        let sizes = current.sizes();
        let Some(smallest) = (0..current.count).filter(|&c| sizes[c] > 0).min_by_key(|&c| (sizes[c], c)) else { break };
        let Some(target) = strongest_neighbor(g, &current.membership, current.count, smallest, None) else { break };
        for m in &mut current.membership {
            if *m == smallest { *m = target; }
        }
        current.count = compact(&mut current.membership);
    }
    current
}

pub fn merge_small(g: &CodeGraph, p: Partition, min_size: usize) -> Partition {
    if p.count <= 1 {
        return p;
    }
    let (mut membership, mut count) = (p.membership, p.count);
    for _ in 0..10 {
        let mut sizes = vec![0usize; count];
        for &c in &membership { sizes[c] += 1; }
        let small: Vec<usize> = (0..count).filter(|&c| sizes[c] > 0 && sizes[c] < min_size).collect();
        if small.is_empty() { break; }
        let mut moved = false;
        for &c in &small {
            if sizes[c] == 0 { continue; }
            if let Some(target) = strongest_neighbor(g, &membership, count, c, Some(&sizes)) {
                for m in &mut membership {
                    if *m == c { *m = target; }
                }
                sizes[target] += sizes[c];
                sizes[c] = 0;
                moved = true;
            }
        }
        if !moved { break; }
        count = compact(&mut membership);
    }
    Partition { membership, count }
}

pub fn directory_partition(inv: &Inventory) -> Partition {
    let mut keys: Vec<String> = inv.files.iter().map(|f| f.dir().to_string()).collect();
    keys.sort();
    keys.dedup();
    let membership = inv.files.iter().map(|f| keys.binary_search_by(|k| k.as_str().cmp(f.dir())).unwrap_or(0)).collect();
    Partition { count: keys.len().max(1), membership }
}

struct MoveCtx<'a> {
    g: &'a WGraph,
    tot: &'a [f64],
    gamma: f64,
    two_m: f64,
}

struct MoveScratch {
    wbuf: Vec<f64>,
    touched: Vec<usize>,
}

fn best_move(
    ctx: &MoveCtx<'_>,
    i: usize,
    cur: usize,
    comm: &[usize],
    parent_filter: Option<(&[usize], usize)>,
    scratch: &mut MoveScratch,
) -> usize {
    let ki = ctx.g.degree(i);
    scratch.touched.clear();
    scratch.touched.push(cur);
    for &(j, w) in &ctx.g.adj[i] {
        if j == i || parent_filter.is_some_and(|(p, par)| p[j] != par) {
            continue;
        }
        let cj = comm[j];
        if scratch.wbuf[cj] == 0.0 && cj != cur {
            scratch.touched.push(cj);
        }
        scratch.wbuf[cj] += w;
    }
    let (mut best, mut best_gain) = (cur, scratch.wbuf[cur] - ctx.gamma * ki * ctx.tot[cur] / ctx.two_m);
    for &c in &scratch.touched {
        let gain = scratch.wbuf[c] - ctx.gamma * ki * ctx.tot[c] / ctx.two_m;
        if gain > best_gain + 1e-12 {
            best_gain = gain;
            best = c;
        }
    }
    for &c in &scratch.touched {
        scratch.wbuf[c] = 0.0;
    }
    best
}

fn local_move(g: &WGraph, comm: &mut [usize], gamma: f64, rng: &mut Rng) -> bool {
    let two_m = 2.0 * g.total();
    if two_m <= 0.0 { return false; }
    let mut tot = vec![0.0f64; g.n];
    for i in 0..g.n { tot[comm[i]] += g.degree(i); }
    let mut order: Vec<usize> = (0..g.n).collect();
    rng.shuffle(&mut order);
    let (mut queue, mut queued) = (VecDeque::from(order), vec![true; g.n]);
    let mut scratch = MoveScratch { wbuf: vec![0.0f64; g.n], touched: Vec::new() };
    let mut improved = false;
    while let Some(i) = queue.pop_front() {
        queued[i] = false;
        let (ci, ki) = (comm[i], g.degree(i));
        tot[ci] -= ki;
        let ctx = MoveCtx { g, tot: &tot, gamma, two_m };
        let best = best_move(&ctx, i, ci, comm, None, &mut scratch);
        tot[best] += ki;
        if best != ci {
            comm[i] = best;
            improved = true;
            for &(j, _) in &g.adj[i] {
                if comm[j] != best && !queued[j] {
                    queued[j] = true;
                    queue.push_back(j);
                }
            }
        }
    }
    improved
}

fn refine_partition(g: &WGraph, comm: &[usize], gamma: f64, rng: &mut Rng) -> Vec<usize> {
    let mut refined: Vec<usize> = (0..g.n).collect();
    let two_m = 2.0 * g.total();
    if two_m <= 0.0 { return refined; }
    let mut tot = vec![0.0f64; g.n];
    for i in 0..g.n { tot[refined[i]] += g.degree(i); }
    let mut order: Vec<usize> = (0..g.n).collect();
    rng.shuffle(&mut order);
    let mut scratch = MoveScratch { wbuf: vec![0.0f64; g.n], touched: Vec::new() };
    for &i in &order {
        let (cur, ki) = (refined[i], g.degree(i));
        tot[cur] -= ki;
        let ctx = MoveCtx { g, tot: &tot, gamma, two_m };
        let best = best_move(&ctx, i, cur, &refined, Some((comm, comm[i])), &mut scratch);
        tot[best] += ki;
        refined[i] = best;
    }
    split_disconnected(g, &refined)
}

fn split_disconnected(g: &WGraph, comm: &[usize]) -> Vec<usize> {
    let (mut out, mut next) = (vec![usize::MAX; g.n], 0usize);
    for start in 0..g.n {
        if out[start] != usize::MAX { continue; }
        let (c, id) = (comm[start], next);
        next += 1;
        out[start] = id;
        let mut stack = vec![start];
        while let Some(node) = stack.pop() {
            for &(j, _) in &g.adj[node] {
                if comm[j] == c && out[j] == usize::MAX {
                    out[j] = id;
                    stack.push(j);
                }
            }
        }
    }
    out
}

fn aggregate(g: &WGraph, comm: &[usize], k: usize) -> WGraph {
    let (mut rows, mut self_loops, mut acc) = (vec![Vec::new(); k], vec![0.0f64; k], vec![0.0; k]);
    for i in 0..g.n { self_loops[comm[i]] += g.self_loops[i]; }
    for i in 0..g.n {
        let (ci, mut touched) = (comm[i], Vec::new());
        for &(j, w) in &g.adj[i] {
            let cj = comm[j];
            if cj == ci {
                self_loops[ci] += w / 2.0;
            } else {
                if acc[cj] == 0.0 { touched.push(cj); }
                acc[cj] += w;
            }
        }
        for cj in touched {
            rows[ci].push((cj, acc[cj]));
            acc[cj] = 0.0;
        }
    }
    let adj = rows
        .into_iter()
        .map(|mut row| {
            row.sort_by_key(|(j, _)| *j);
            let mut sums: Vec<(usize, f64)> = Vec::new();
            for (j, w) in row {
                match sums.last_mut() {
                    Some((lj, lw)) if *lj == j => *lw += w,
                    _ => sums.push((j, w)),
                }
            }
            sums
        })
        .collect();
    WGraph { n: k, adj, self_loops }
}

fn compact(comm: &mut [usize]) -> usize {
    let max = comm.iter().copied().max().unwrap_or(0);
    let (mut map, mut next) = (vec![usize::MAX; max + 1], 0usize);
    for c in comm.iter_mut() {
        if map[*c] == usize::MAX {
            map[*c] = next;
            next += 1;
        }
        *c = map[*c];
    }
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_cliques() -> CodeGraph {
        CodeGraph::from_edges(6, &[(0, 1, 1.0), (1, 2, 1.0), (0, 2, 1.0), (3, 4, 1.0), (4, 5, 1.0), (3, 5, 1.0), (2, 3, 0.1)])
    }

    #[test]
    fn separates_cliques_is_deterministic_and_handles_empty() {
        let g = two_cliques();
        let (a, b) = (partition(&g, 1.0, 42), partition(&g, 1.0, 42));
        assert_eq!(a.membership, b.membership);
        assert_eq!(a.count, 2);
        assert_eq!(a.membership[0], a.membership[1]);
        assert_ne!(a.membership[0], a.membership[3]);
        let empty = partition(&CodeGraph::from_edges(0, &[]), 1.0, 1);
        assert_eq!(empty.count, 0);
    }

    #[test]
    fn connectivity_refinement_and_cap_guarantees() {
        let g = CodeGraph::from_edges(4, &[(0, 1, 1.0), (2, 3, 1.0)]);
        let wg = WGraph { n: g.n, adj: g.adj.clone(), self_loops: vec![0.0; g.n] };
        let split = split_disconnected(&wg, &[0, 0, 0, 0]);
        assert_ne!(split[0], split[2]);
        let mut rng = Rng(7);
        let refined = refine_partition(&wg, &[0, 0, 0, 0], 1.0, &mut rng);
        assert_ne!(refined[0], refined[2]);

        let p = Partition { membership: vec![0, 0, 1, 1], count: 2 };
        assert_eq!(merge_until_at_most(&g, p, 1).count, 2, "disconnected components never merge");
        let chain = CodeGraph::from_edges(4, &[(0, 1, 1.0), (1, 2, 0.2), (2, 3, 1.0)]);
        assert_eq!(merge_until_at_most(&chain, Partition { membership: vec![0, 0, 1, 1], count: 2 }, 1).count, 1);
        let mut sparse = vec![5, 5, 2, 2, 9];
        assert_eq!(compact(&mut sparse), 3);
        assert_eq!(sparse, vec![0, 0, 1, 1, 2]);
    }
}
