use std::collections::HashMap;
use std::f64::consts::TAU;

use serde_json::{Value, json};

const ITERATIONS: usize = 60;
const CELL_SIZE: f64 = 96.0;
const REPULSION_RADIUS: f64 = 96.0;
const MAX_CELL_NEIGHBORS: usize = 24;
const MAX_BUCKET_SCAN: usize = MAX_CELL_NEIGHBORS * 4;
const IDEAL_EDGE_LEN: f64 = 48.0;
const SPRING_STIFFNESS: f64 = 0.08;
const REPULSION_STRENGTH: f64 = 24.0;
const GRAVITY: f64 = 0.025;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point2D {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct LayoutEdge {
    pub from: usize,
    pub to: usize,
    pub weight: f64,
}

/// Computes deterministic 2D coordinates in O(N) per iteration using a spatial-hash grid
/// for cell-local repulsion, spring attraction along edges, and gentle centering gravity.
pub fn compute_layout(node_ids: &[&str], edges: &[LayoutEdge]) -> Vec<Point2D> {
    let n = node_ids.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![Point2D { x: 0.0, y: 0.0 }];
    }

    let spread = ((n as f64).sqrt() * 44.0).max(90.0);
    let mut xs = Vec::with_capacity(n);
    let mut ys = Vec::with_capacity(n);

    for id in node_ids {
        let h1 = splitmix64(fnv1a_64(id.as_bytes()));
        let h2 = splitmix64(h1);
        let u_angle = (h1 >> 11) as f64 / ((1u64 << 53) as f64);
        let u_rad = (h2 >> 11) as f64 / ((1u64 << 53) as f64);
        let angle = u_angle * TAU;
        let radius = spread * (0.15 + 0.85 * u_rad.sqrt());
        xs.push(radius * angle.cos());
        ys.push(radius * angle.sin());
    }

    let table_size = (n * 2).next_power_of_two().max(64);
    let mask = table_size - 1;
    let mut head = vec![usize::MAX; table_size];
    let mut next = vec![usize::MAX; n];
    let mut cell_x = vec![0i32; n];
    let mut cell_y = vec![0i32; n];
    let mut fx = vec![0.0f64; n];
    let mut fy = vec![0.0f64; n];

    let rep_r2 = REPULSION_RADIUS * REPULSION_RADIUS;

    for iter in 0..ITERATIONS {
        fx.fill(0.0);
        fy.fill(0.0);
        head.fill(usize::MAX);

        // Populate spatial hash grid in O(N)
        for i in 0..n {
            let cx = quantize_cell(xs[i]);
            let cy = quantize_cell(ys[i]);
            cell_x[i] = cx;
            cell_y[i] = cy;
            let bucket = cell_hash(cx, cy) & mask;
            next[i] = head[bucket];
            head[bucket] = i;
        }

        // Cell-local repulsion across 3x3 neighborhood (bounded per cell => strict O(N))
        for i in 0..n {
            let cx = cell_x[i];
            let cy = cell_y[i];
            let xi = xs[i];
            let yi = ys[i];
            let mut rfx = 0.0f64;
            let mut rfy = 0.0f64;

            for dcy in -1..=1 {
                let ny = cy.saturating_add(dcy);
                for dcx in -1..=1 {
                    let nx = cx.saturating_add(dcx);
                    let mut cur = head[cell_hash(nx, ny) & mask];
                    let mut checked = 0usize;
                    let mut scanned = 0usize;
                    while cur != usize::MAX
                        && checked < MAX_CELL_NEIGHBORS
                        && scanned < MAX_BUCKET_SCAN
                    {
                        let j = cur;
                        cur = next[cur];
                        scanned += 1;
                        if j == i || cell_x[j] != nx || cell_y[j] != ny {
                            continue;
                        }
                        checked += 1;
                        let dx = xi - xs[j];
                        let dy = yi - ys[j];
                        let dist_sq = dx * dx + dy * dy;
                        if dist_sq < rep_r2 {
                            if dist_sq < 1e-9 {
                                let tie = ((i.wrapping_mul(31) ^ j.wrapping_mul(17)) as f64)
                                    * 0.618_033_988_75
                                    * TAU;
                                rfx += tie.cos() * REPULSION_STRENGTH;
                                rfy += tie.sin() * REPULSION_STRENGTH;
                            } else {
                                let dist = dist_sq.sqrt();
                                let overlap = 1.0 - dist / REPULSION_RADIUS;
                                let mag = REPULSION_STRENGTH * overlap * overlap;
                                rfx += (dx / dist) * mag;
                                rfy += (dy / dist) * mag;
                            }
                        }
                    }
                }
            }

            fx[i] += rfx;
            fy[i] += rfy;
        }

        // Spring attraction along edges in O(E)
        for e in edges {
            if e.from >= n || e.to >= n || e.from == e.to {
                continue;
            }
            let w = if e.weight.is_finite() {
                e.weight.clamp(0.4, 2.5)
            } else {
                1.0
            };
            let dx = xs[e.to] - xs[e.from];
            let dy = ys[e.to] - ys[e.from];
            let dist = dx.hypot(dy);
            if dist > 1e-6 && dist.is_finite() {
                let force = (dist - IDEAL_EDGE_LEN) * SPRING_STIFFNESS * w;
                let ux = dx / dist;
                let uy = dy / dist;
                fx[e.from] += ux * force;
                fy[e.from] += uy * force;
                fx[e.to] -= ux * force;
                fy[e.to] -= uy * force;
            }
        }

        // Gentle centering gravity + cooled displacement clamp
        let progress = iter as f64 / ITERATIONS as f64;
        let max_step = 48.0 * (1.0 - 0.90 * progress);

        for i in 0..n {
            fx[i] -= xs[i] * GRAVITY;
            fy[i] -= ys[i] * GRAVITY;
            let mag = fx[i].hypot(fy[i]);
            if mag.is_finite() && mag > 1e-9 {
                let step = mag.min(max_step);
                xs[i] += (fx[i] / mag) * step;
                ys[i] += (fy[i] / mag) * step;
            }
            if !xs[i].is_finite() {
                xs[i] = 0.0;
            }
            if !ys[i].is_finite() {
                ys[i] = 0.0;
            }
        }
    }

    // Recenter centroid to (0, 0) and sanitize coordinates
    let inv_n = 1.0 / (n as f64);
    let mean_x = xs.iter().copied().sum::<f64>() * inv_n;
    let mean_y = ys.iter().copied().sum::<f64>() * inv_n;
    let cx = if mean_x.is_finite() { mean_x } else { 0.0 };
    let cy = if mean_y.is_finite() { mean_y } else { 0.0 };

    (0..n)
        .map(|i| Point2D {
            x: sanitize_coord(xs[i] - cx),
            y: sanitize_coord(ys[i] - cy),
        })
        .collect()
}

/// Attaches deterministic numeric `"x"` and `"y"` fields to every node in a `/api/graph`
/// JSON response while preserving all existing node and edge fields.
pub fn attach_graph_coordinates(graph: &mut Value) {
    let Some(nodes_len) = graph
        .get("nodes")
        .and_then(Value::as_array)
        .map(Vec::len)
    else {
        return;
    };
    if nodes_len == 0 {
        return;
    }

    let node_ids: Vec<String> = graph["nodes"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .enumerate()
                .map(|(i, n)| {
                    n.get("id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("node_{i}"))
                })
                .collect()
        })
        .unwrap_or_default();

    let id_to_idx: HashMap<&str, usize> = node_ids
        .iter()
        .enumerate()
        .map(|(i, id)| (id.as_str(), i))
        .collect();

    let mut edges = Vec::new();
    if let Some(edge_arr) = graph.get("edges").and_then(Value::as_array) {
        edges.reserve(edge_arr.len());
        for e in edge_arr {
            let Some(from_id) = e.get("from").and_then(Value::as_str) else {
                continue;
            };
            let Some(to_id) = e.get("to").and_then(Value::as_str) else {
                continue;
            };
            if let (Some(&from), Some(&to)) = (id_to_idx.get(from_id), id_to_idx.get(to_id)) {
                let weight = e.get("weight").and_then(Value::as_f64).unwrap_or(1.0);
                edges.push(LayoutEdge { from, to, weight });
            }
        }
    }

    let id_refs: Vec<&str> = node_ids.iter().map(String::as_str).collect();
    let coords = compute_layout(&id_refs, &edges);

    if let Some(node_arr) = graph.get_mut("nodes").and_then(Value::as_array_mut) {
        for (node, pt) in node_arr.iter_mut().zip(coords) {
            if let Some(obj) = node.as_object_mut() {
                obj.insert("x".to_owned(), json!(pt.x));
                obj.insert("y".to_owned(), json!(pt.y));
            }
        }
    }
}

fn quantize_cell(coord: f64) -> i32 {
    if !coord.is_finite() {
        return 0;
    }
    (coord / CELL_SIZE).clamp(-1_000_000.0, 1_000_000.0).floor() as i32
}

fn cell_hash(cx: i32, cy: i32) -> usize {
    let a = (cx as u32 as u64).wrapping_mul(0x9E37_79B1_85EB_CA87);
    let b = (cy as u32 as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    let h = a ^ b.rotate_left(27);
    (h ^ (h >> 33)) as usize
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn sanitize_coord(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    let rounded = (v * 100.0).round() / 100.0;
    if rounded == 0.0 { 0.0 } else { rounded }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn layout_is_deterministic_across_runs() {
        let ids: Vec<String> = (0..40).map(|i| format!("mem_record_{i:03}")).collect();
        let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let edges: Vec<LayoutEdge> = (0..39)
            .map(|i| LayoutEdge {
                from: i,
                to: (i + 1) % 40,
                weight: 1.0 + (i % 3) as f64 * 0.25,
            })
            .collect();

        let run_a = compute_layout(&id_refs, &edges);
        let run_b = compute_layout(&id_refs, &edges);
        assert_eq!(run_a, run_b);
        assert!(run_a.iter().all(|p| p.x.is_finite() && p.y.is_finite()));
    }

    #[test]
    fn layout_handles_edge_cases_with_finite_non_nan_coords() {
        assert!(compute_layout(&[], &[]).is_empty());

        let single = compute_layout(&["only_one"], &[]);
        assert_eq!(single, vec![Point2D { x: 0.0, y: 0.0 }]);

        // Identical IDs (exact overlap at start) + NaN/Inf/negative weights + self-loop + OOB edge
        let dup_ids = vec!["same", "same", "same", "other"];
        let bad_edges = vec![
            LayoutEdge { from: 0, to: 1, weight: f64::NAN },
            LayoutEdge { from: 1, to: 2, weight: f64::INFINITY },
            LayoutEdge { from: 2, to: 3, weight: -10.0 },
            LayoutEdge { from: 0, to: 0, weight: 1.0 },
            LayoutEdge { from: 0, to: 99, weight: 1.0 },
        ];
        let coords = compute_layout(&dup_ids, &bad_edges);
        assert_eq!(coords.len(), 4);
        for p in &coords {
            assert!(p.x.is_finite() && !p.x.is_nan());
            assert!(p.y.is_finite() && !p.y.is_nan());
        }
    }

    #[test]
    fn connected_nodes_stay_closer_than_disconnected_nodes() {
        let ids: Vec<String> = (0..30).map(|i| format!("node_{i:02}")).collect();
        let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();

        // Build 5 tight connected pairs (0-1, 2-3, 4-5, 6-7, 8-9); remaining 20 nodes are disconnected
        let edges = vec![
            LayoutEdge { from: 0, to: 1, weight: 1.5 },
            LayoutEdge { from: 2, to: 3, weight: 1.5 },
            LayoutEdge { from: 4, to: 5, weight: 1.5 },
            LayoutEdge { from: 6, to: 7, weight: 1.5 },
            LayoutEdge { from: 8, to: 9, weight: 1.5 },
        ];
        let coords = compute_layout(&id_refs, &edges);

        let dist = |a: usize, b: usize| {
            (coords[a].x - coords[b].x).hypot(coords[a].y - coords[b].y)
        };

        let conn_avg = edges.iter().map(|e| dist(e.from, e.to)).sum::<f64>() / edges.len() as f64;

        let mut disconn_sum = 0.0;
        let mut disconn_cnt = 0usize;
        for i in 10..30 {
            for j in (i + 1)..30 {
                disconn_sum += dist(i, j);
                disconn_cnt += 1;
            }
        }
        let disconn_avg = disconn_sum / disconn_cnt as f64;

        assert!(
            conn_avg < disconn_avg * 0.65,
            "expected connected average distance ({conn_avg:.2}) to be substantially smaller than disconnected ({disconn_avg:.2})"
        );
    }

    #[test]
    fn layout_runs_fast_on_500_nodes() {
        let ids: Vec<String> = (0..500).map(|i| format!("scale_node_{i:04}")).collect();
        let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut edges = Vec::with_capacity(1000);
        for i in 0..500 {
            edges.push(LayoutEdge {
                from: i,
                to: (i + 1) % 500,
                weight: 1.0,
            });
            edges.push(LayoutEdge {
                from: i,
                to: (i * 7 + 13) % 500,
                weight: 0.8,
            });
        }

        let start = Instant::now();
        let coords = compute_layout(&id_refs, &edges);
        let elapsed = start.elapsed();

        assert_eq!(coords.len(), 500);
        assert!(coords.iter().all(|p| p.x.is_finite() && p.y.is_finite()));
        assert!(
            elapsed.as_millis() < 1000,
            "expected 500-node O(N) spatial-hash layout under 1s, took {:?}",
            elapsed
        );
    }

    #[test]
    fn layout_stays_fast_and_finite_under_degenerate_single_cell_collapse() {
        // All 500 nodes share the exact same ID so they initialize to the exact same cell/point.
        // The unconditional MAX_BUCKET_SCAN cap keeps bucket traversal strictly O(N).
        let ids = vec!["identical_node_id"; 500];
        let start = Instant::now();
        let coords = compute_layout(&ids, &[]);
        let elapsed = start.elapsed();

        assert_eq!(coords.len(), 500);
        assert!(coords.iter().all(|p| p.x.is_finite() && p.y.is_finite()));
        assert!(
            elapsed.as_millis() < 1000,
            "expected 500 collapsed nodes under 1s, took {:?}",
            elapsed
        );
    }

    #[test]
    fn attach_graph_coordinates_preserves_existing_fields() {
        let mut graph = json!({
            "total_matching": 2,
            "capped": false,
            "nodes": [
                {"id": "rec_a", "title": "Alpha", "project": "p1", "degree": 1},
                {"id": "rec_b", "title": "Beta", "project": "p1", "degree": 1}
            ],
            "edges": [
                {"from": "rec_a", "to": "rec_b", "relation": "references", "origin": "explicit", "weight": 1.0, "evidence": []}
            ]
        });

        attach_graph_coordinates(&mut graph);

        let nodes = graph["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0]["id"], "rec_a");
        assert_eq!(nodes[0]["title"], "Alpha");
        assert!(nodes[0]["x"].as_f64().unwrap().is_finite());
        assert!(nodes[0]["y"].as_f64().unwrap().is_finite());
        assert!(nodes[1]["x"].as_f64().unwrap().is_finite());
        assert!(nodes[1]["y"].as_f64().unwrap().is_finite());
    }
}
