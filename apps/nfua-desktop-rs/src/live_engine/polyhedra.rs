//! Procedural Scene 3: `polyhedra` — a slowly tumbling crystal that morphs continuously through
//! the Platonic solids and the Kepler–Poinsot star polyhedra, rendered by a small pure-Rust
//! software rasteriser (flat-shaded facets, tight bounding-box z-buffer, z-tested anti-aliased
//! glowing edges, faint armillary cage).
//!
//! # Geometry
//! Every shape of the cycle is one of two fixed triangle meshes whose vertices only slide along
//! fixed directions, so each morph is a smooth interpolation of a few scalars:
//!
//! * **Octahedral mesh** ("jitterbug" + stella spikes): the 12 points `(0, ±a, ±b)` (and cyclic
//!   permutations) with `b = 1`, `a = r`; 8 octant triangles (each split into 3 around an apex
//!   that can rise into a spike) + the 6 square holes as 12 triangles.
//!   `r = 0` → **octahedron**, `r = 0, spike = 1` → **stella octangula** (tips at `(±1, ±1, ±1)`),
//!   `r = 1` → **cuboctahedron**, `r = 1/φ` → **icosahedron** `(0, ±1, ±φ)`.
//! * **Icosahedral mesh** (rhombic triacontahedron): 12 icosahedron directions `w`, 20 dodecahedron
//!   directions `d`, and the 30 edge-midpoint directions `m`; each rhombus `(w, d, w', d')` is four
//!   triangles around its `m` point. Three radii `(ρw, ρd, ρm)` give, *exactly*:
//!   **icosahedron**, **small stellated dodecahedron**, **great dodecahedron**, **great stellated
//!   dodecahedron** and **dodecahedron** (all faces of the stellations lie in the 12 face planes of
//!   the core dodecahedron — checked by the unit tests).
//!
//! The two meshes meet at the icosahedron (identical vertices and faces), where the cycle swaps mesh
//! during a dwell, invisibly.
//!
//! # Rendering
//! The whole drawing stays inside the projected cage sphere: one fixed square per screen size
//! (≈ 19 % of a 4K frame), split into 32 × 32 px tiles. Its backdrop (radial gradient + ordered
//! dither + the static silhouette ring) is cached once. Each frame bins its front facets (the
//! meshes are closed, so back faces are culled) and lines into the tiles they can touch; only
//! tiles touched now or last frame are restored and redrawn, each with its own 2 KB `u16` depth
//! buffer (quantised over the crystal's depth span), and they reach the X server as at most 16
//! disjoint rectangles. Tile rows run on a pool of at most 4 threads (one core complex), small
//! frames on the calling thread. Every pixel's value depends only on the frame and its own
//! coordinates, never on the tile split, so incremental frames are pixel-identical to full ones.

use super::{live_worker_count, lock, palette, split_rows, DirtyRect, LiveColor, LiveDirty, WorkerPool};
use std::sync::OnceLock;

type V3 = [f64; 3];

#[inline]
fn add(a: V3, b: V3) -> V3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
#[inline]
fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
#[inline]
fn mul(a: V3, s: f64) -> V3 {
    [a[0] * s, a[1] * s, a[2] * s]
}
#[inline]
fn dot(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
#[inline]
fn cross(a: V3, b: V3) -> V3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}
#[inline]
fn len(a: V3) -> f64 {
    dot(a, a).sqrt()
}
fn normalize(a: V3) -> V3 {
    let l = len(a);
    if l > 0.0 {
        mul(a, 1.0 / l)
    } else {
        a
    }
}
#[inline]
fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

/// The golden ratio φ = (1 + √5) / 2.
pub const PHI: f64 = std::f64::consts::GOLDEN_RATIO;

/// Phase units per full morph cycle. The desktop advances `live_phase` by 0.45 / s ×
/// `wallpaper.live_speed` and wraps it at 1000, so one cycle lasts ≈ 89 s at speed 1 (≈ 178 s at
/// the default 0.5) and 40 divides the wrap: the loop is seamless.
const CYCLE: f64 = 50.0;
/// The wrap period of `live_phase`; rotation speeds are whole turns per period.
const PHASE_WRAP: f64 = 1000.0;
/// Radius of the cage sphere (object units). Every shape is normalised to a circumradius ≤ 1.4.
const CAGE_R: f64 = 1.5;
/// Camera distance from the centre (object units).
const CAM_DIST: f64 = 6.0;

// ---------------------------------------------------------------------------
// Meshes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct MeshEdge {
    a: u16,
    b: u16,
    f0: u16,
    /// Second adjacent face (`u16::MAX` when the edge borders only one face).
    f1: u16,
}

struct Mesh {
    nverts: usize,
    tris: Vec<[u16; 3]>,
    edges: Vec<MeshEdge>,
}

impl Mesh {
    /// Build from triangles, orienting each one so `det(a, b, c) > 0` at the reference positions
    /// (both meshes are star-shaped around the origin there), and derive the edge adjacency.
    fn new(nverts: usize, mut tris: Vec<[u16; 3]>, reference: &[V3]) -> Self {
        for t in &mut tris {
            let (a, b, c) = (reference[t[0] as usize], reference[t[1] as usize], reference[t[2] as usize]);
            if dot(a, cross(b, c)) < 0.0 {
                t.swap(1, 2);
            }
        }
        let mut map: std::collections::BTreeMap<(u16, u16), Vec<u16>> = std::collections::BTreeMap::new();
        for (fi, t) in tris.iter().enumerate() {
            for k in 0..3 {
                let (a, b) = (t[k], t[(k + 1) % 3]);
                map.entry((a.min(b), a.max(b))).or_default().push(fi as u16);
            }
        }
        let edges = map
            .into_iter()
            .map(|((a, b), fs)| MeshEdge {
                a,
                b,
                f0: fs[0],
                f1: fs.get(1).copied().unwrap_or(u16::MAX),
            })
            .collect();
        Self { nverts, tris, edges }
    }
}

/// Fixed icosahedral directions shared by the icosahedral mesh and the tests.
struct IcoGeom {
    /// 12 unit icosahedron vertex directions (`(0, ±1, ±φ)` and cyclic permutations).
    w: Vec<V3>,
    /// 20 unit dodecahedron vertex directions (= icosahedron face centres).
    d: Vec<V3>,
    /// 30 rhombi `(w_i, face_a, w_j, face_b)`: icosahedron edge `w_i w_j` with its two faces.
    rhombi: Vec<(usize, usize, usize, usize)>,
    /// `ŵ · d̂` for a face's own vertex (= icosahedron face-centre radius / circumradius).
    cos_wd: f64,
    /// `|ŵ · d̂|` for the far stellation planes meeting at a great stellated tip.
    cos_far: f64,
    /// `ŵ · m̂` (icosahedron edge-midpoint radius / circumradius).
    cos_wm: f64,
    /// `d̂ · m̂` (dodecahedron edge-midpoint radius / circumradius).
    cos_dm: f64,
}

fn ico_geom() -> &'static IcoGeom {
    static G: OnceLock<IcoGeom> = OnceLock::new();
    G.get_or_init(|| {
        let mut w = Vec::with_capacity(12);
        for s1 in [1.0, -1.0] {
            for s2 in [1.0, -1.0] {
                w.push(normalize([0.0, s1, s2 * PHI]));
                w.push(normalize([s1, s2 * PHI, 0.0]));
                w.push(normalize([s2 * PHI, 0.0, s1]));
            }
        }
        let adj = 1.0 / 5f64.sqrt();
        let near = |a: usize, b: usize| (dot(w[a], w[b]) - adj).abs() < 1e-9;
        let mut faces = Vec::with_capacity(20);
        for i in 0..12 {
            for j in i + 1..12 {
                for k in j + 1..12 {
                    if near(i, j) && near(j, k) && near(i, k) {
                        faces.push([i, j, k]);
                    }
                }
            }
        }
        let d: Vec<V3> = faces.iter().map(|f| normalize(add(add(w[f[0]], w[f[1]]), w[f[2]]))).collect();
        let mut rhombi = Vec::with_capacity(30);
        for i in 0..12 {
            for j in i + 1..12 {
                if near(i, j) {
                    let fs: Vec<usize> =
                        (0..faces.len()).filter(|&f| faces[f].contains(&i) && faces[f].contains(&j)).collect();
                    rhombi.push((i, fs[0], j, fs[1]));
                }
            }
        }
        let f0 = faces[0];
        let cos_wd = dot(w[f0[0]], d[0]);
        let cos_far = d
            .iter()
            .map(|dd| dot(w[f0[0]], *dd).abs())
            .filter(|c| *c > 0.05)
            .fold(f64::MAX, f64::min);
        let (i, _, j, _) = rhombi[0];
        let m = normalize(add(w[i], w[j]));
        let cos_wm = dot(w[i], m);
        let cos_dm = dot(d[rhombi[0].1], m);
        IcoGeom { w, d, rhombi, cos_wd, cos_far, cos_wm, cos_dm }
    })
}

/// Octahedral ("jitterbug") mesh: vertices 0..12 = `(0, ±a, ±b)` slots, 12..20 = octant apexes.
fn jit_index(slot: usize, sa: f64, sb: f64) -> u16 {
    (slot * 4 + usize::from(sa < 0.0) * 2 + usize::from(sb < 0.0)) as u16
}

const OCTANTS: [[f64; 3]; 8] = [
    [1.0, 1.0, 1.0],
    [1.0, 1.0, -1.0],
    [1.0, -1.0, 1.0],
    [1.0, -1.0, -1.0],
    [-1.0, 1.0, 1.0],
    [-1.0, 1.0, -1.0],
    [-1.0, -1.0, 1.0],
    [-1.0, -1.0, -1.0],
];

fn jit_positions(r: f64, spike: f64, out: &mut Vec<V3>) {
    out.clear();
    let (a, b) = (r, 1.0);
    for slot in 0..3 {
        for (sa, sb) in [(1.0, 1.0), (1.0, -1.0), (-1.0, 1.0), (-1.0, -1.0)] {
            out.push(match slot {
                0 => [0.0, sa * a, sb * b],
                1 => [sa * a, sb * b, 0.0],
                _ => [sa * b, 0.0, sb * a],
            });
        }
    }
    for s in OCTANTS {
        let [p0, p1, p2] = jit_octant(s).map(|i| out[i as usize]);
        let c = mul(add(add(p0, p1), p2), 1.0 / 3.0);
        out.push(add(c, mul(sub(s, c), spike)));
    }
}

/// The three slot vertices of octant `s`.
fn jit_octant(s: [f64; 3]) -> [u16; 3] {
    [jit_index(0, s[1], s[2]), jit_index(1, s[0], s[1]), jit_index(2, s[0], s[2])]
}

fn jit_mesh() -> &'static Mesh {
    static M: OnceLock<Mesh> = OnceLock::new();
    M.get_or_init(|| {
        let mut tris = Vec::with_capacity(36);
        for (oi, s) in OCTANTS.iter().enumerate() {
            let [p0, p1, p2] = jit_octant(*s);
            let ap = (12 + oi) as u16;
            tris.extend([[p0, p1, ap], [p1, p2, ap], [p2, p0, ap]]);
        }
        for sx in [1.0, -1.0] {
            // Square at x = ±b: diagonal (b, 0, ±a), corners (a, ±b, 0).
            let (d0, d1) = (jit_index(2, sx, 1.0), jit_index(2, sx, -1.0));
            tris.push([d0, d1, jit_index(1, sx, 1.0)]);
            tris.push([d0, d1, jit_index(1, sx, -1.0)]);
            // Square at y = ±b: diagonal (±a, b, 0), corners (0, a, ±b).
            let (d0, d1) = (jit_index(1, 1.0, sx), jit_index(1, -1.0, sx));
            tris.push([d0, d1, jit_index(0, sx, 1.0)]);
            tris.push([d0, d1, jit_index(0, sx, -1.0)]);
            // Square at z = ±b: diagonal (0, ±a, b), corners (±b, 0, a).
            let (d0, d1) = (jit_index(0, 1.0, sx), jit_index(0, -1.0, sx));
            tris.push([d0, d1, jit_index(2, 1.0, sx)]);
            tris.push([d0, d1, jit_index(2, -1.0, sx)]);
        }
        let mut reference = Vec::new();
        jit_positions(0.5, 0.3, &mut reference);
        Mesh::new(20, tris, &reference)
    })
}

/// Icosahedral mesh: vertices 0..12 = `w`, 12..32 = `d`, 32..62 = rhombus centres `m`.
fn ico_positions(rw: f64, rd: f64, rm: f64, out: &mut Vec<V3>) {
    let g = ico_geom();
    out.clear();
    out.extend(g.w.iter().map(|v| mul(*v, rw)));
    out.extend(g.d.iter().map(|v| mul(*v, rd)));
    out.extend(g.rhombi.iter().map(|&(i, _, j, _)| mul(normalize(add(g.w[i], g.w[j])), rm)));
}

fn ico_mesh() -> &'static Mesh {
    static M: OnceLock<Mesh> = OnceLock::new();
    M.get_or_init(|| {
        let g = ico_geom();
        let mut tris = Vec::with_capacity(120);
        for (k, &(i, fa, j, fb)) in g.rhombi.iter().enumerate() {
            let (wi, wj, da, db, m) = (i as u16, j as u16, (12 + fa) as u16, (12 + fb) as u16, (32 + k) as u16);
            tris.extend([[wi, da, m], [da, wj, m], [wj, db, m], [db, wi, m]]);
        }
        let mut reference = Vec::new();
        ico_positions(1.0, 1.1, 0.9, &mut reference);
        Mesh::new(62, tris, &reference)
    })
}

// ---------------------------------------------------------------------------
// Keyframes + timeline
// ---------------------------------------------------------------------------

/// The named solids the morph cycle dwells on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Solid {
    Octahedron,
    StellaOctangula,
    Cuboctahedron,
    Icosahedron,
    SmallStellatedDodecahedron,
    GreatDodecahedron,
    GreatStellatedDodecahedron,
    Dodecahedron,
}

#[cfg(test)]
impl Solid {
    pub const ALL: [Solid; 8] = [
        Solid::Octahedron,
        Solid::StellaOctangula,
        Solid::Cuboctahedron,
        Solid::Icosahedron,
        Solid::SmallStellatedDodecahedron,
        Solid::GreatDodecahedron,
        Solid::GreatStellatedDodecahedron,
        Solid::Dodecahedron,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Solid::Octahedron => "octahedron",
            Solid::StellaOctangula => "stella octangula",
            Solid::Cuboctahedron => "cuboctahedron",
            Solid::Icosahedron => "icosahedron",
            Solid::SmallStellatedDodecahedron => "small stellated dodecahedron",
            Solid::GreatDodecahedron => "great dodecahedron",
            Solid::GreatStellatedDodecahedron => "great stellated dodecahedron",
            Solid::Dodecahedron => "dodecahedron",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Shape {
    /// Octahedral mesh: square-hole ratio `r = a / b`, spike height `t`.
    Jit { r: f64, t: f64 },
    /// Icosahedral mesh radii.
    Ico { rw: f64, rd: f64, rm: f64 },
}

/// A keyframe: shape on its mesh + displayed circumradius (object units).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Key {
    solid: Solid,
    shape: Shape,
    radius: f64,
}

fn key(solid: Solid, icosahedral_mesh: bool) -> Key {
    let g = ico_geom();
    let s5 = 5f64.sqrt();
    // Dodecahedron with inradius 1: faces on the planes `ŵ·x = 1`; its vertices at 1 / cos_wd.
    let rd_dod = 1.0 / g.cos_wd;
    let (shape, radius) = match solid {
        Solid::Octahedron => (Shape::Jit { r: 0.0, t: 0.0 }, 1.0),
        Solid::StellaOctangula => (Shape::Jit { r: 0.0, t: 1.0 }, 1.3),
        Solid::Cuboctahedron => (Shape::Jit { r: 1.0, t: 0.0 }, 1.0),
        Solid::Icosahedron if !icosahedral_mesh => (Shape::Jit { r: 1.0 / PHI, t: 0.0 }, 1.0),
        Solid::Icosahedron => (Shape::Ico { rw: 1.0, rd: g.cos_wd, rm: g.cos_wm }, 1.0),
        // Tips at the 12 icosahedron points √5·ŵ, spikes on the 12 dodecahedron faces.
        Solid::SmallStellatedDodecahedron => (Shape::Ico { rw: s5, rd: rd_dod, rm: rd_dod * g.cos_dm }, 1.3),
        // Same 12 vertices, 20 triangular dimples down to the dodecahedron vertices.
        Solid::GreatDodecahedron => (Shape::Ico { rw: s5, rd: rd_dod, rm: s5 * g.cos_wm }, 1.12),
        // 20 triangular spikes on the icosahedron √5·ŵ, tips where three far planes meet.
        Solid::GreatStellatedDodecahedron => (Shape::Ico { rw: s5, rd: 1.0 / g.cos_far, rm: s5 * g.cos_wm }, 1.4),
        Solid::Dodecahedron => (Shape::Ico { rw: 1.0, rd: rd_dod, rm: rd_dod * g.cos_dm }, 1.0),
    };
    Key { solid, shape, radius }
}

/// `(seconds at the default speed, from, to)`; `from == to` is a dwell. Consecutive segments
/// share keys; the mesh swap happens between the two icosahedron dwells (identical shapes).
fn timeline() -> &'static [(f64, Key, Key)] {
    static T: OnceLock<Vec<(f64, Key, Key)>> = OnceLock::new();
    T.get_or_init(|| {
        use Solid::*;
        let j = |s| key(s, false);
        let i = |s| key(s, true);
        vec![
            (4.0, j(Octahedron), j(Octahedron)),
            (4.0, j(Octahedron), j(StellaOctangula)),
            (5.0, j(StellaOctangula), j(StellaOctangula)),
            (5.0, j(StellaOctangula), j(Cuboctahedron)),
            (2.0, j(Cuboctahedron), j(Cuboctahedron)),
            (3.5, j(Cuboctahedron), j(Icosahedron)),
            (2.5, j(Icosahedron), j(Icosahedron)),
            (2.5, i(Icosahedron), i(Icosahedron)),
            (5.0, i(Icosahedron), i(SmallStellatedDodecahedron)),
            (5.0, i(SmallStellatedDodecahedron), i(SmallStellatedDodecahedron)),
            (3.5, i(SmallStellatedDodecahedron), i(GreatDodecahedron)),
            (3.0, i(GreatDodecahedron), i(GreatDodecahedron)),
            (4.0, i(GreatDodecahedron), i(GreatStellatedDodecahedron)),
            (5.0, i(GreatStellatedDodecahedron), i(GreatStellatedDodecahedron)),
            (5.0, i(GreatStellatedDodecahedron), i(Dodecahedron)),
            (5.0, i(Dodecahedron), i(Dodecahedron)),
            (4.0, i(Dodecahedron), i(Icosahedron)),
            (1.5, i(Icosahedron), i(Icosahedron)),
            (1.5, j(Icosahedron), j(Icosahedron)),
            (5.0, j(Icosahedron), j(Octahedron)),
        ]
    })
}

/// Cosine ease-in-out (`0 → 1`, zero velocity at both ends).
fn ease(x: f64) -> f64 {
    0.5 - 0.5 * (std::f64::consts::PI * x.clamp(0.0, 1.0)).cos()
}

/// Shape at cycle position `u ∈ [0, 1)`: `(shape, radius, dwell solid if resting on one)`.
fn shape_at(u: f64) -> (Shape, f64, Option<Solid>) {
    let tl = timeline();
    let total: f64 = tl.iter().map(|s| s.0).sum();
    let mut t = u.rem_euclid(1.0) * total;
    for &(secs, from, to) in tl {
        if t < secs {
            let e = ease(t / secs);
            if from == to {
                return (from.shape, from.radius, Some(from.solid));
            }
            let shape = match (from.shape, to.shape) {
                (Shape::Jit { r: r0, t: t0 }, Shape::Jit { r: r1, t: t1 }) => Shape::Jit {
                    r: lerp(r0, r1, e),
                    // Spikes retract before the squares open (and grow back after they close).
                    t: lerp(t0, t1, e),
                },
                (Shape::Ico { rw: a0, rd: b0, rm: c0 }, Shape::Ico { rw: a1, rd: b1, rm: c1 }) => {
                    Shape::Ico { rw: lerp(a0, a1, e), rd: lerp(b0, b1, e), rm: lerp(c0, c1, e) }
                }
                _ => unreachable!("timeline segments never cross meshes"),
            };
            return (shape, lerp(from.radius, to.radius, e), None);
        }
        t -= secs;
    }
    let last = tl[tl.len() - 1].2;
    (last.shape, last.radius, None)
}

fn cycle_pos(phase: f32) -> f64 {
    (f64::from(phase) / CYCLE).rem_euclid(1.0)
}

/// Vertex positions (normalised to the shape's display circumradius) + the mesh they belong to.
fn build_shape(shape: Shape, radius: f64, out: &mut Vec<V3>) -> &'static Mesh {
    let mesh = match shape {
        Shape::Jit { r, t } => {
            jit_positions(r, t, out);
            jit_mesh()
        }
        Shape::Ico { rw, rd, rm } => {
            ico_positions(rw, rd, rm, out);
            ico_mesh()
        }
    };
    let maxr = out.iter().map(|p| len(*p)).fold(0.0, f64::max);
    if maxr > 0.0 {
        let s = radius / maxr;
        for p in out.iter_mut() {
            *p = mul(*p, s);
        }
    }
    mesh
}

/// Object rotation at `phase`: three incommensurate whole-turn rates per 1000-unit wrap.
fn rotation(phase: f64, turns: [f64; 3], tilt: [f64; 3]) -> [[f64; 3]; 3] {
    let tau = std::f64::consts::TAU;
    let wrap = phase.rem_euclid(PHASE_WRAP) / PHASE_WRAP;
    let (a, b, c) = (tau * turns[0] * wrap + tilt[0], tau * turns[1] * wrap + tilt[1], tau * turns[2] * wrap + tilt[2]);
    let (sa, ca) = a.sin_cos();
    let (sb, cb) = b.sin_cos();
    let (sc, cc) = c.sin_cos();
    let ry = [[ca, 0.0, sa], [0.0, 1.0, 0.0], [-sa, 0.0, ca]];
    let rx = [[1.0, 0.0, 0.0], [0.0, cb, -sb], [0.0, sb, cb]];
    let rz = [[cc, -sc, 0.0], [sc, cc, 0.0], [0.0, 0.0, 1.0]];
    mat_mul(mat_mul(rx, ry), rz)
}

fn mat_mul(a: [[f64; 3]; 3], b: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut o = [[0.0; 3]; 3];
    for (i, row) in o.iter_mut().enumerate() {
        for (j, v) in row.iter_mut().enumerate() {
            *v = (0..3).map(|k| a[i][k] * b[k][j]).sum();
        }
    }
    o
}

fn mat_apply(m: &[[f64; 3]; 3], p: V3) -> V3 {
    [dot(m[0], p), dot(m[1], p), dot(m[2], p)]
}

// ---------------------------------------------------------------------------
// Frame preparation (single-threaded, tiny) + tiled rasterisation
// ---------------------------------------------------------------------------

/// Tile edge (px). One tile's `u16` depth buffer is 2 KB and stays in L1 while it is drawn.
const TILE: usize = 32;
/// Tile columns are tracked as bits of one `u128` per tile row.
const MAX_TILE_COLS: usize = 128;
/// Empty depth. Depth is quantised distance: 0 = nearest, `Z_EMPTY - 1` = farthest.
const Z_EMPTY: u16 = u16::MAX;
/// Render threads at most: 4 stay within one core complex's shared L3 on large multi-die parts
/// and wake few cores at high frame rates.
const MAX_THREADS: usize = 4;
/// Frames with fewer tiles to draw stay on the calling thread (no wake-ups at all).
const SERIAL_TILES: u32 = 64;
/// Upload rectangles per incremental frame (the desktop's per-frame request budget).
const MAX_RECTS: usize = super::MAX_PRESENT_STRIPS;

/// The scene's own small pool (see [`MAX_THREADS`]); the shared live pool is sized for the
/// full-screen scenes.
fn poly_pool() -> &'static WorkerPool {
    static POOL: OnceLock<WorkerPool> = OnceLock::new();
    POOL.get_or_init(|| WorkerPool::new(live_worker_count().min(MAX_THREADS)))
}

/// One screen-space triangle: vertices, quantised depth plane, packed colour.
struct RTri {
    p: [[f32; 2]; 3],
    y0: f32,
    y1: f32,
    /// Quantised depth `q(x, y) = qa·x + qb·y + qc` (smaller = nearer, see [`Frame::depth`]).
    qa: f32,
    qb: f32,
    qc: f32,
    col: u32,
}

/// One anti-aliased, z-tested additive line segment.
struct RLine {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    /// Core colour × strength (0..255 scale).
    core: [f32; 3],
    /// Glow colour × strength.
    glow: [f32; 3],
    /// Distance (px) past which the segment adds nothing.
    reach: f32,
    /// Multiplier when the segment is hidden behind a facet (0 = invisible).
    hidden: f32,
    /// Whether `glow` has any non-zero channel.
    has_glow: bool,
    /// Polyline piece: pixels past the end point belong to the next piece (no double-lit joints).
    open_end: bool,
}

/// Per-line constants of the row kernel.
struct LineK {
    dx: f32,
    dy: f32,
    inv_len2: f32,
    dt_dx: f32,
    reach2: f32,
    /// Row span for full `reach`: centre `x0 + (yc - y0) · dx_dy`, half-width `half` (`None` when near-horizontal).
    slope: Option<(f32, f32)>,
    /// Row span for core-only (`core_r`): used when the line has no glow or is fully hidden in a tile.
    slope_core: Option<(f32, f32)>,
    /// Linearised z-buffer visibility threshold `zt(t) = zt0 + dzt · t`:
    /// pixel is visible iff `zq == Z_EMPTY || f32::from(zq) >= zt(t)`.
    zt0: f32,
    dzt: f32,
    zt_lo: f32,
    zt_hi: f32,
}

impl LineK {
    fn new(l: &RLine, iz0: f32, iz1: f32, core_r: f32, iz_hi: f32, qscale: f32) -> Option<Self> {
        let (dx, dy) = (l.x1 - l.x0, l.y1 - l.y0);
        let len2 = dx * dx + dy * dy;
        if len2 < 1e-6 {
            return None;
        }
        let inv_len2 = 1.0 / len2;
        let (slope, slope_core) = if dy.abs() > 1e-3 {
            let len = len2.sqrt();
            let dx_dy = dx / dy;
            let inv_ady = len / dy.abs();
            (Some((dx_dy, l.reach * inv_ady)), Some((dx_dy, (core_r + 0.5) * inv_ady)))
        } else {
            (None, None)
        };
        const INV_BIAS: f32 = 1.0 / 0.993;
        let zt0 = (iz_hi - iz0 * INV_BIAS) * qscale;
        let zt1 = (iz_hi - iz1 * INV_BIAS) * qscale;
        Some(Self {
            dx,
            dy,
            inv_len2,
            dt_dx: dx * inv_len2,
            reach2: l.reach * l.reach,
            slope,
            slope_core,
            zt0,
            dzt: zt1 - zt0,
            zt_lo: zt0.min(zt1),
            zt_hi: zt0.max(zt1),
        })
    }
}

struct Frame {
    tris: Vec<RTri>,
    lines: Vec<RLine>,
    /// Core half-width and glow radius (px).
    hw: f32,
    glow_r: f32,
    /// Row-kernel constants of `lines` (`None` = degenerate, draws nothing).
    line_k: Vec<Option<LineK>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct View {
    cx: f64,
    cy: f64,
    /// Focal length in px.
    f: f64,
    /// Device pixel scale (1 at 1080p, 2 at 4K).
    px: f64,
}

impl View {
    fn new(w: u32, h: u32) -> Self {
        let (wf, hf) = (f64::from(w), f64::from(h));
        let unit = 0.19 * hf.min(wf * 0.9);
        Self { cx: wf * 0.54, cy: hf * 0.50, f: unit * CAM_DIST, px: (hf / 1080.0).max(0.5) }
    }

    /// Screen position + `iz` of a view-space point.
    fn project(&self, p: V3) -> (f64, f64, f64) {
        let z = p[2] + CAM_DIST;
        (self.cx + self.f * p[0] / z, self.cy - self.f * p[1] / z, CAM_DIST / z)
    }

    /// Projected radius of the cage sphere's silhouette.
    fn cage_px(&self) -> f64 {
        self.f * CAGE_R / (CAM_DIST * CAM_DIST - CAGE_R * CAGE_R).sqrt()
    }

    fn glow_r(&self) -> f64 {
        5.0 * self.px
    }

    /// The fixed region every frame draws into: cage silhouette + glow margin, clipped.
    fn region(&self, w: u32, h: u32) -> DirtyRect {
        let r = self.cage_px() + self.glow_r() + 3.0 * self.px + 2.0;
        DirtyRect {
            x0: ((self.cx - r).floor() as i32).clamp(0, w as i32),
            y0: ((self.cy - r).floor() as i32).clamp(0, h as i32),
            x1: ((self.cx + r).ceil() as i32).clamp(0, w as i32),
            y1: ((self.cy + r).ceil() as i32).clamp(0, h as i32),
        }
    }
}

/// Per-frame colours of the crystal, its edges and the armillary cage rings.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PolyPalette {
    /// Glowing edge halo and bright edge core.
    accent: [f32; 3],
    core_col: [f32; 3],
    /// Armillary cage ring lines.
    cage: [f32; 3],
    /// Facet shading: dark / lit titanium base, specular glint, fresnel rim, back rim, fill light.
    dark: [f64; 3],
    light: [f64; 3],
    spec: [f64; 3],
    fres: [f64; 3],
    rim: [f64; 3],
    fill: [f64; 3],
}

/// Colours baked into the cached backdrop: the halo gradient and the cage's silhouette ring.
/// They stay fixed for a theme (`hue_shift` uses a neutral midnight), so the cache never goes
/// stale while the crystal's own colours change every frame.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PolyBackdrop {
    outer: [f64; 3],
    center: [f64; 3],
    ring: [f32; 3],
}

/// The signature Cyan Ice crystal.
const CYAN_ICE: PolyPalette = PolyPalette {
    accent: [0.0, 200.0, 255.0],
    core_col: [150.0, 232.0, 255.0],
    cage: [30.0, 70.0, 105.0],
    dark: [17.0, 28.0, 46.0],
    light: [31.0, 51.0, 82.0],
    spec: [200.0, 228.0, 255.0],
    fres: [0.0, 200.0, 255.0],
    rim: [255.0, 186.0, 92.0],
    fill: [112.0, 82.0, 210.0],
};

/// `#060910` at the rim of the glow → `#0d1726` at the crystal's centre.
const CYAN_ICE_BACKDROP: PolyBackdrop = PolyBackdrop { outer: [6.0, 9.0, 16.0], center: [13.0, 23.0, 38.0], ring: [26.0, 52.0, 80.0] };

impl PolyPalette {
    /// Palette of `color` at scene clock `phase` (`accent` = the shell accent colour).
    fn new(color: LiveColor, accent: [u8; 3], phase: f32) -> Self {
        let Some(t) = palette::tones(color, accent, phase) else { return CYAN_ICE };
        let d = |c: [f32; 3]| c.map(f64::from);
        let (glow, core) = (t.glow, t.core);
        // Borealis keeps a violet fill and a teal back rim (the soft violet-emerald sheen);
        // the other themes light the back rim with the bright core.
        let (rim, fill) = match color {
            LiveColor::Borealis => ([0.0, 224.0, 200.0], [168.0, 85.0, 247.0]),
            _ => (palette::mix(core, t.second, 0.5), t.second),
        };
        Self {
            accent: glow,
            core_col: core,
            cage: palette::mix([22.0, 24.0, 30.0], glow, 0.34),
            dark: d(palette::mix([15.0, 17.0, 23.0], glow, 0.05)),
            light: d(palette::mix([26.0, 29.0, 38.0], glow, 0.12)),
            spec: d(palette::mix(core, [255.0; 3], 0.4)),
            fres: d(glow),
            rim: d(rim),
            fill: d(fill),
        }
    }
}

impl PolyBackdrop {
    fn new(color: LiveColor, accent: [u8; 3]) -> Self {
        let tinted = |outer: [f64; 3], center: [f64; 3], ring: [u8; 3]| Self { outer, center, ring: palette::rgb(ring) };
        match color {
            LiveColor::Default => CYAN_ICE_BACKDROP,
            // Deep arctic midnight `#040a14` → `#071522`.
            LiveColor::Borealis => tinted([4.0, 10.0, 20.0], [7.0, 21.0, 34.0], [14, 70, 70]),
            // Warm dark obsidian.
            LiveColor::Crimson => tinted([10.0, 6.0, 8.0], [32.0, 13.0, 18.0], [84, 22, 40]),
            LiveColor::Emerald => tinted([5.0, 10.0, 9.0], [10.0, 28.0, 22.0], [16, 72, 46]),
            LiveColor::Violet => tinted([8.0, 6.0, 16.0], [22.0, 14.0, 40.0], [58, 30, 88]),
            LiveColor::Gold => tinted([11.0, 9.0, 5.0], [32.0, 23.0, 10.0], [84, 62, 14]),
            LiveColor::Accent => {
                let g = palette::tones(color, accent, 0.0).map_or([0.0; 3], |t| t.glow);
                let c = palette::mix([7.0, 9.0, 14.0], g, 0.06);
                Self { outer: [6.0, 8.0, 12.0], center: c.map(f64::from), ring: palette::mix([16.0, 18.0, 24.0], g, 0.26) }
            }
            // Neutral deep midnight `#0a0f1a`: the crystal turns through the prism over it.
            LiveColor::HueShift => tinted([5.0, 8.0, 13.0], [10.0, 15.0, 26.0], [34, 40, 54]),
        }
    }
}

const BAYER4: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];

/// Backdrop: the theme's rim colour at the edge of the glow → its centre colour behind the
/// crystal, as a 1024-entry Q8 lookup over the squared normalised distance (no sqrt per pixel).
struct Backdrop {
    cx2: i64,
    cy2: i64,
    /// Glow radius² in doubled-coordinate units.
    rg2: i64,
    lut: Vec<[u16; 3]>,
}

impl Backdrop {
    fn new(w: u32, h: u32, view: &View, colors: &PolyBackdrop) -> Self {
        let rg = 0.70 * f64::from(w.max(h)).max(1.0);
        let (outer, center) = (colors.outer, colors.center);
        let lut = (0..=1024)
            .map(|i| {
                let t2 = f64::from(i) / 1024.0;
                let s = (1.0 - t2).powi(2);
                let c = |k: usize| ((outer[k] + (center[k] - outer[k]) * s) * 256.0).round() as u16;
                [c(0), c(1), c(2)]
            })
            .collect();
        Self {
            cx2: (view.cx * 2.0).round() as i64,
            cy2: (view.cy * 2.0).round() as i64,
            rg2: ((rg * 2.0) * (rg * 2.0)) as i64,
            lut,
        }
    }

    #[inline]
    fn px(&self, x: usize, y: usize) -> u32 {
        let dx = (x as i64) * 2 + 1 - self.cx2;
        let dy = (y as i64) * 2 + 1 - self.cy2;
        let idx = (((dx * dx + dy * dy) * 1024) / self.rg2).min(1024) as usize;
        let c = self.lut[idx];
        let d = u32::from(BAYER4[y & 3][x & 3]) * 16 + 8;
        let ch = |v: u16| ((u32::from(v) + d) >> 8).min(255);
        0xFF00_0000 | (ch(c[0]) << 16) | (ch(c[1]) << 8) | ch(c[2])
    }
}

pub struct PolyhedraEngine {
    size: (u32, u32),
    view: Option<View>,
    backdrop: Option<Backdrop>,
    /// Fixed drawing region for the current size.
    region: DirtyRect,
    /// Cached backdrop of `region` with the cage's silhouette ring, BGRA bytes, row-major at
    /// region width.
    bg_region: Vec<u8>,
    /// Region of the frame the surface holds.
    prev_region: Option<DirtyRect>,
    /// Tile edge (px; [`TILE`] unless the region is wider than [`MAX_TILE_COLS`] tiles) and the
    /// tile grid over `region`.
    tile: usize,
    tiles_x: usize,
    tiles_y: usize,
    /// Per tile row, bit `c` = tile column `c` holds a facet or line this frame / the last one.
    cur_tiles: Vec<u128>,
    prev_tiles: Vec<u128>,
    /// Tiles redrawn this frame (always a superset of `cur_tiles | prev_tiles`).
    draw_tiles: Vec<u128>,
    /// Indices of the facets / lines touching each tile (row-major), in drawing order.
    tri_bins: Vec<Vec<u32>>,
    line_bins: Vec<Vec<u32>>,
    /// Reusable DP tables for `plan_dirty` (zero per-frame heap allocations).
    dp_best: Vec<[u64; MAX_RECTS + 1]>,
    dp_from: Vec<[usize; MAX_RECTS + 1]>,
    verts: Vec<V3>,
    color: LiveColor,
    accent: [u8; 3],
    /// Backdrop colours `bg_region` / `backdrop` were built with.
    bg_colors: PolyBackdrop,
}

impl Default for PolyhedraEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// Bits `0..n` set.
fn low_bits(n: usize) -> u128 {
    if n >= 128 {
        u128::MAX
    } else {
        (1u128 << n) - 1
    }
}

/// X extent of the triangle `p` inside the horizontal slab `[ya, yb]`.
fn tri_slab_x(p: &[[f32; 2]; 3], ya: f32, yb: f32) -> Option<(f32, f32)> {
    let (mut lo, mut hi) = (f32::MAX, f32::MIN);
    for k in 0..3 {
        let (a, b) = (p[k], p[(k + 1) % 3]);
        if a[1] >= ya && a[1] <= yb {
            lo = lo.min(a[0]);
            hi = hi.max(a[0]);
        }
        for yy in [ya, yb] {
            if (a[1] - yy) * (b[1] - yy) < 0.0 {
                let x = a[0] + (yy - a[1]) * (b[0] - a[0]) / (b[1] - a[1]);
                lo = lo.min(x);
                hi = hi.max(x);
            }
        }
    }
    (lo <= hi).then_some((lo, hi))
}

/// X extent of the segment inside the horizontal slab `[ya, yb]`.
fn seg_slab_x(l: &RLine, ya: f32, yb: f32) -> Option<(f32, f32)> {
    let dy = l.y1 - l.y0;
    if dy.abs() < 1e-6 {
        return (l.y0 >= ya && l.y0 <= yb).then(|| (l.x0.min(l.x1), l.x0.max(l.x1)));
    }
    let (ta, tb) = ((ya - l.y0) / dy, (yb - l.y0) / dy);
    let (t0, t1) = (ta.min(tb).max(0.0), ta.max(tb).min(1.0));
    if t0 > t1 {
        return None;
    }
    let (xa, xb) = (l.x0 + (l.x1 - l.x0) * t0, l.x0 + (l.x1 - l.x0) * t1);
    Some((xa.min(xb), xa.max(xb)))
}

impl PolyhedraEngine {
    pub fn new() -> Self {
        Self {
            size: (0, 0),
            view: None,
            backdrop: None,
            region: DirtyRect { x0: 0, y0: 0, x1: 0, y1: 0 },
            bg_region: Vec::new(),
            prev_region: None,
            tile: TILE,
            tiles_x: 0,
            tiles_y: 0,
            cur_tiles: Vec::new(),
            prev_tiles: Vec::new(),
            draw_tiles: Vec::new(),
            tri_bins: Vec::new(),
            line_bins: Vec::new(),
            dp_best: Vec::new(),
            dp_from: Vec::new(),
            verts: Vec::new(),
            color: LiveColor::Default,
            accent: [0, 120, 215],
            bg_colors: CYAN_ICE_BACKDROP,
        }
    }

    /// Select the colour theme (`wallpaper.live_color`) and the shell accent it may follow. A
    /// theme with other backdrop colours rebuilds the cached backdrop (next frame is a full one).
    pub fn set_color(&mut self, color: LiveColor, accent: [u8; 3]) {
        self.color = color;
        self.accent = accent;
    }

    fn ensure_size(&mut self, w: u32, h: u32) {
        let colors = PolyBackdrop::new(self.color, self.accent);
        if self.size == (w, h) && self.view.is_some() && self.bg_colors == colors {
            return;
        }
        let view = View::new(w, h);
        let bd = Backdrop::new(w, h, &view, &colors);
        let r = view.region(w, h);
        let rw = (r.x1 - r.x0).max(0) as usize;
        let rh = (r.y1 - r.y0).max(0) as usize;
        let mut bg = vec![0u8; rw * rh * 4];
        for (dy, row) in bg.chunks_exact_mut((rw * 4).max(1)).take(rh).enumerate() {
            for (dx, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                px.copy_from_slice(&bd.px(r.x0 as usize + dx, r.y0 as usize + dy).to_le_bytes());
            }
        }
        // The cage's silhouette ring never moves: bake it into the cached backdrop.
        let ring = (view.cx as f32, view.cy as f32, view.cage_px() as f32, (0.5 * view.px) as f32, colors.ring);
        draw_ring(&mut bg, rw * 4, (r.x0 as usize, r.y0 as usize), (r.x0 as usize, r.x1 as usize), (r.y0 as usize, r.y1 as usize), ring);
        let mut tile = TILE;
        while rw.div_ceil(tile) > MAX_TILE_COLS {
            tile += TILE;
        }
        let (tx, ty) = (rw.div_ceil(tile), rh.div_ceil(tile));
        self.size = (w, h);
        self.bg_colors = colors;
        self.view = Some(view);
        self.backdrop = Some(bd);
        self.region = r;
        self.bg_region = bg;
        self.tile = tile;
        self.tiles_x = tx;
        self.tiles_y = ty;
        self.cur_tiles = vec![0; ty];
        self.prev_tiles = vec![0; ty];
        self.draw_tiles = vec![0; ty];
        self.tri_bins = vec![Vec::new(); tx * ty];
        self.line_bins = vec![Vec::new(); tx * ty];
        self.dp_best = vec![[u64::MAX; MAX_RECTS + 1]; ty + 1];
        self.dp_from = vec![[0usize; MAX_RECTS + 1]; ty + 1];
        self.prev_region = None;
    }

    /// Render a full frame into BGRA32.
    pub fn render_bgra(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32) {
        let _ = self.render_bgra_dirty(dst, w, h, phase, false);
    }

    /// Render a frame. With `incremental` (the surface still holds this engine's previous frame,
    /// untouched apart from the same icon overlay) only the 32 px tiles the crystal, its edges or
    /// the cage rings cover now or covered last frame are restored and redrawn; they come back as
    /// at most [`MAX_RECTS`] disjoint rectangles (`LiveDirty::Rects`), every pixel of which was
    /// redrawn from scratch. Otherwise the whole frame (`Full`).
    pub fn render_bgra_dirty(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32, incremental: bool) -> LiveDirty {
        let iw = w as usize;
        let ih = h as usize;
        if iw == 0 || ih == 0 || dst.len() < iw * ih * 4 {
            return LiveDirty::Full;
        }
        self.ensure_size(w, h);
        let stride = iw * 4;
        let incremental = incremental && self.prev_region == Some(self.region);

        if !incremental {
            // Whole backdrop from the gradient function (bit-identical to the region cache).
            let pool = poly_pool();
            let parts = if ih < 256 { 1 } else { pool.workers() };
            let per = ih.div_ceil(parts);
            let spans: Vec<(usize, usize)> = (0..parts).map(|i| (i * per, ((i + 1) * per).min(ih))).collect();
            let bd = self.backdrop.as_ref().expect("backdrop");
            let jobs = split_rows(&mut dst[..ih * stride], stride, &spans);
            let job = |i: usize| {
                let mut g = lock(&jobs[i]);
                let (y0, _, ref mut chunk) = *g;
                for (dy, row) in chunk.chunks_exact_mut(stride).enumerate() {
                    for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        px.copy_from_slice(&bd.px(x, y0 + dy).to_le_bytes());
                    }
                }
            };
            pool.run(jobs.len(), &job);
        }

        let region = self.region;
        let mut rects = Vec::new();
        if !region.is_empty() {
            let frame = self.prepare(phase);
            self.bin(&frame);
            if incremental {
                rects = self.plan_dirty();
            } else {
                let all = low_bits(self.tiles_x);
                self.draw_tiles.fill(all);
            }
            self.raster(dst, stride, &frame);
            std::mem::swap(&mut self.prev_tiles, &mut self.cur_tiles);
        }
        self.prev_region = Some(region);
        if incremental {
            LiveDirty::Rects(rects)
        } else {
            LiveDirty::Full
        }
    }

    /// Geometry, transform, shading and projection of one frame.
    fn prepare(&mut self, phase: f32) -> Frame {
        let view = self.view.expect("view");
        let pal = PolyPalette::new(self.color, self.accent, phase);
        let (shape, radius, _) = shape_at(cycle_pos(phase));
        let mut verts = std::mem::take(&mut self.verts);
        let mesh = build_shape(shape, radius, &mut verts);
        let ph = f64::from(phase);
        let rot = rotation(ph, [31.0, 19.0, 7.0], [0.35, 0.55, 0.2]);
        let vv: Vec<V3> = verts.iter().map(|p| mat_apply(&rot, *p)).collect();
        let proj: Vec<(f64, f64, f64)> = vv.iter().map(|p| view.project(*p)).collect();
        debug_assert_eq!(vv.len(), mesh.nverts);

        // Depth quantisation range: the crystal's own `iz` span plus a small margin (facets are
        // planar, so their interior never leaves it); 65 534 steps across it.
        let (mut iz_lo, mut iz_hi) = (f64::MAX, f64::MIN);
        for p in &proj {
            iz_lo = iz_lo.min(p.2);
            iz_hi = iz_hi.max(p.2);
        }
        let span = (iz_hi - iz_lo).max(1e-3);
        let (iz_lo, iz_hi) = (iz_lo - 0.02 * span, iz_hi + 0.02 * span);
        let qscale = f64::from(Z_EMPTY - 1) / (iz_hi - iz_lo);

        // Face normals (view space, mesh winding = outward) and validity.
        let normals: Vec<Option<V3>> = mesh
            .tris
            .iter()
            .map(|t| {
                let (a, b, c) = (vv[t[0] as usize], vv[t[1] as usize], vv[t[2] as usize]);
                let n = cross(sub(b, a), sub(c, a));
                let l = len(n);
                (l > 1e-10).then(|| mul(n, 1.0 / l))
            })
            .collect();

        let cam = [0.0, 0.0, -CAM_DIST];
        let key = normalize([-0.55, 0.65, -0.55]);
        let fill = normalize([0.75, -0.25, -0.45]);
        let back = normalize([0.25, 0.45, 1.0]);
        let mut tris = Vec::with_capacity(mesh.tris.len());
        let mut front = vec![false; mesh.tris.len()];
        let mut vert_front = vec![false; mesh.nverts];
        for (fi, (t, n)) in mesh.tris.iter().zip(&normals).enumerate() {
            let Some(n) = *n else { continue };
            let centre = mul(add(add(vv[t[0] as usize], vv[t[1] as usize]), vv[t[2] as usize]), 1.0 / 3.0);
            let v = normalize(sub(cam, centre));
            // Back faces: both meshes are closed, so whatever a back face covers, a nearer front
            // face covers too (planar facet: the sign holds over the whole triangle).
            if dot(n, v) < 0.0 {
                continue;
            }
            front[fi] = true;
            vert_front[t[0] as usize] = true;
            vert_front[t[1] as usize] = true;
            vert_front[t[2] as usize] = true;
            let (pa, pb, pc) = (proj[t[0] as usize], proj[t[1] as usize], proj[t[2] as usize]);
            let (x0, y0, z0) = pa;
            let (x1, y1, z1) = pb;
            let (x2, y2, z2) = pc;
            let den = (x1 - x0) * (y2 - y0) - (x2 - x0) * (y1 - y0);
            if den.abs() < 1e-7 {
                continue;
            }
            let a = ((z1 - z0) * (y2 - y0) - (z2 - z0) * (y1 - y0)) / den;
            let b = ((x1 - x0) * (z2 - z0) - (x2 - x0) * (z1 - z0)) / den;
            let c = z0 - a * x0 - b * y0;
            let col = shade(&pal, n, v, key, fill, back);
            tris.push(RTri {
                p: [[x0 as f32, y0 as f32], [x1 as f32, y1 as f32], [x2 as f32, y2 as f32]],
                y0: y0.min(y1).min(y2) as f32,
                y1: y0.max(y1).max(y2) as f32,
                qa: (-a * qscale) as f32,
                qb: (-b * qscale) as f32,
                qc: ((iz_hi - c) * qscale) as f32,
                col,
            });
        }

        let hw = (0.6 * view.px) as f32;
        let core_r = hw + 0.5;
        let glow_r = view.glow_r() as f32;
        let core_reach = hw + 1.0;
        let glow_reach = glow_r.max(core_reach);
        let iz_hi_f = iz_hi as f32;
        let qscale_f = qscale as f32;
        let mut lines = Vec::with_capacity(mesh.edges.len() + 200);
        let mut line_k = Vec::with_capacity(mesh.edges.len() + 200);
        // Cage first (drawn beneath the crystal's own edges): two great circles turning on their
        // own slow axes, like the rings of an armillary sphere.
        let cage_rot = rotation(ph, [-13.0, 7.0, 5.0], [1.1, 0.4, 0.0]);
        for (k, tilt) in [(0usize, 0.0f64), (1, std::f64::consts::FRAC_PI_2)] {
            let segs = 96;
            let tilt_rot = rotation(0.0, [0.0; 3], [tilt * 0.5, 0.3, 0.0]);
            let pt = |i: usize| -> (f64, f64, f64) {
                let a = std::f64::consts::TAU * i as f64 / segs as f64;
                let (s, c) = a.sin_cos();
                let p = if k == 0 { [c * CAGE_R, 0.0, s * CAGE_R] } else { [0.0, c * CAGE_R, s * CAGE_R] };
                view.project(mat_apply(&cage_rot, mat_apply(&tilt_rot, p)))
            };
            let mut prev = pt(0);
            for i in 1..=segs {
                let cur = pt(i);
                let rl = RLine {
                    x0: prev.0 as f32,
                    y0: prev.1 as f32,
                    x1: cur.0 as f32,
                    y1: cur.1 as f32,
                    core: pal.cage,
                    glow: [0.0; 3],
                    reach: core_reach,
                    hidden: 0.25,
                    has_glow: false,
                    open_end: true,
                };
                line_k.push(LineK::new(&rl, prev.2 as f32, cur.2 as f32, core_r, iz_hi_f, qscale_f));
                lines.push(rl);
                prev = cur;
            }
        }

        // Crystal edges: every fold of the surface, weighted by how sharp it is (flat internal
        // splits fade out, so subdivisions never show and creases fade in continuously).
        let (accent, core_col) = (pal.accent, pal.core_col);
        for e in &mesh.edges {
            let n0 = normals[e.f0 as usize];
            let n1 = if e.f1 == u16::MAX { None } else { normals[e.f1 as usize] };
            let crease = match (n0, n1) {
                (Some(a), Some(b)) => smoothstep(0.0006, 0.02, 1.0 - dot(a, b)),
                (Some(_), None) | (None, Some(_)) => 1.0,
                (None, None) => 0.0,
            } as f32;
            if crease <= 0.002 {
                continue;
            }
            let (pa, pb) = (proj[e.a as usize], proj[e.b as usize]);
            if (pa.0 - pb.0).abs() + (pa.1 - pb.1).abs() < 0.05 {
                continue;
            }
            // Strictly back-hemisphere edges (both adjacent faces and both endpoints belong only
            // to back-facing triangles of the closed manifold) are always occluded by front faces
            // so their glow is never visible: shrink their reach from `glow_r` to `core_reach`.
            let strictly_back = e.f1 != u16::MAX
                && !front[e.f0 as usize]
                && !front[e.f1 as usize]
                && !vert_front[e.a as usize]
                && !vert_front[e.b as usize];
            let glow = if strictly_back { [0.0; 3] } else { accent.map(|c| c * 0.42 * crease) };
            let has_glow = !strictly_back && (glow[0] > 0.0 || glow[1] > 0.0 || glow[2] > 0.0);
            let reach = if has_glow { glow_reach } else { core_reach };
            let rl = RLine {
                x0: pa.0 as f32,
                y0: pa.1 as f32,
                x1: pb.0 as f32,
                y1: pb.1 as f32,
                core: core_col.map(|c| c * 0.95 * crease),
                glow,
                reach,
                hidden: 0.13,
                has_glow,
                open_end: false,
            };
            line_k.push(LineK::new(&rl, pa.2 as f32, pb.2 as f32, core_r, iz_hi_f, qscale_f));
            lines.push(rl);
        }
        self.verts = verts;
        Frame { tris, lines, hw, glow_r, line_k }
    }

    /// Bin every facet and line into the tiles it can touch (conservatively: per tile row, its
    /// extent inside that row's slab, widened by a pixel / its reach) and mark `cur_tiles`.
    fn bin(&mut self, frame: &Frame) {
        let tile = self.tile;
        let (tx, ty) = (self.tiles_x, self.tiles_y);
        let r = self.region;
        let (rx0, ry0, ry1) = (r.x0 as f32, r.y0 as f32, r.y1 as f32);
        let ts = tile as f32;
        // Clear only bins populated on the previous frame instead of scanning the entire grid.
        for j in 0..ty {
            let mut m = self.cur_tiles[j] | self.prev_tiles[j];
            while m != 0 {
                let c = m.trailing_zeros() as usize;
                m &= m - 1;
                let idx = j * tx + c;
                self.tri_bins[idx].clear();
                self.line_bins[idx].clear();
            }
        }
        self.cur_tiles.fill(0);
        if tx == 0 || ty == 0 {
            return;
        }
        // Inclusive tile index range covering `[lo, hi]` px along an axis starting at `o`.
        let span = |lo: f32, hi: f32, o: f32, n: usize| -> Option<(usize, usize)> {
            let a = ((lo - o) / ts).floor();
            let b = ((hi - o) / ts).floor();
            if b < 0.0 || a >= n as f32 || a > b {
                return None;
            }
            Some((a.max(0.0) as usize, (b as usize).min(n - 1)))
        };
        let slab = |j: usize| (ry0 + (j * tile) as f32, (ry0 + ((j + 1) * tile) as f32).min(ry1));
        for (i, t) in frame.tris.iter().enumerate() {
            let Some((j0, j1)) = span(t.y0 - 1.0, t.y1 + 1.0, ry0, ty) else { continue };
            for j in j0..=j1 {
                let (ya, yb) = slab(j);
                let Some((lo, hi)) = tri_slab_x(&t.p, ya - 1.0, yb + 1.0) else { continue };
                let Some((c0, c1)) = span(lo - 1.0, hi + 1.0, rx0, tx) else { continue };
                for c in c0..=c1 {
                    self.tri_bins[j * tx + c].push(i as u32);
                }
                self.cur_tiles[j] |= low_bits(c1 + 1) & !low_bits(c0);
            }
        }
        for (i, l) in frame.lines.iter().enumerate() {
            let (dx, dy) = (l.x1 - l.x0, l.y1 - l.y0);
            if dx * dx + dy * dy < 1e-6 {
                continue;
            }
            let m = l.reach + 1.0;
            let Some((j0, j1)) = span(l.y0.min(l.y1) - m, l.y0.max(l.y1) + m, ry0, ty) else { continue };
            for j in j0..=j1 {
                let (ya, yb) = slab(j);
                let Some((lo, hi)) = seg_slab_x(l, ya - m, yb + m) else { continue };
                let Some((c0, c1)) = span(lo - m, hi + m, rx0, tx) else { continue };
                for c in c0..=c1 {
                    self.line_bins[j * tx + c].push(i as u32);
                }
                self.cur_tiles[j] |= low_bits(c1 + 1) & !low_bits(c0);
            }
        }
    }

    /// Choose the incremental upload rectangles: every tile drawn now or last frame must be
    /// covered; the cover is at most [`MAX_RECTS`] disjoint rectangles (groups of whole tile rows
    /// × runs of the group's tile columns), the group split minimising the covered area (a small
    /// dynamic programme over tile rows). Sets `draw_tiles` to exactly the covered tiles, so every
    /// pixel of every rectangle is redrawn from scratch (the overlay is composited onto it once).
    fn plan_dirty(&mut self) -> Vec<DirtyRect> {
        let ty = self.tiles_y;
        let masks: Vec<u128> = (0..ty).map(|j| self.cur_tiles[j] | self.prev_tiles[j]).collect();
        let runs = |m: u128| (m & !(m << 1)).count_ones() as usize;
        const NONE: u64 = u64::MAX;
        // best[j][k]: least cost covering rows `0..j` with exactly `k` rectangles.
        self.dp_best.fill([NONE; MAX_RECTS + 1]);
        self.dp_from.fill([0usize; MAX_RECTS + 1]);
        let best = &mut self.dp_best;
        let from = &mut self.dp_from;
        best[0][0] = 0;
        for j in 1..=ty {
            let mut m = 0u128;
            for i in (0..j).rev() {
                m |= masks[i];
                let n = runs(m);
                if n > MAX_RECTS {
                    break;
                }
                // Area in tiles, plus a little per request so equal areas prefer fewer rects.
                let cost = u64::from(m.count_ones()) * (j - i) as u64 * 16 + n as u64;
                for k in n..=MAX_RECTS {
                    let b = best[i][k - n];
                    if b != NONE && b + cost < best[j][k] {
                        best[j][k] = b + cost;
                        from[j][k] = i;
                    }
                }
            }
        }
        self.draw_tiles.fill(0);
        let Some(mut k) = (0..=MAX_RECTS).filter(|&k| best[ty][k] != NONE).min_by_key(|&k| (best[ty][k], k)) else {
            // Unreachable (a single group over every row fits as long as one row does); keep a
            // safe fallback: the whole region.
            self.draw_tiles.fill(low_bits(self.tiles_x));
            return vec![self.region];
        };
        let (tile, r) = (self.tile as i32, self.region);
        let mut rects = Vec::new();
        let mut j = ty;
        while j > 0 {
            let i = from[j][k];
            let m = masks[i..j].iter().fold(0u128, |a, b| a | b);
            for row in &mut self.draw_tiles[i..j] {
                *row = m;
            }
            let mut rest = m;
            while rest != 0 {
                let c0 = rest.trailing_zeros();
                let c1 = c0 + (!(rest >> c0)).trailing_zeros().min(128 - c0);
                rest &= !(low_bits(c1 as usize) & !low_bits(c0 as usize));
                rects.push(DirtyRect {
                    x0: r.x0 + c0 as i32 * tile,
                    y0: r.y0 + i as i32 * tile,
                    x1: (r.x0 + c1 as i32 * tile).min(r.x1),
                    y1: (r.y0 + j as i32 * tile).min(r.y1),
                });
            }
            k -= runs(m);
            j = i;
        }
        rects.reverse();
        rects
    }

    /// Draw every tile of `draw_tiles`: restore its backdrop, the cage silhouette ring and (when it
    /// holds any this frame) its binned facets and lines. Tile rows are grouped into balanced bands
    /// on the scene pool to minimise synchronisation overhead and reuse per-band scratch buffers.
    fn raster(&mut self, dst: &mut [u8], stride: usize, frame: &Frame) {
        let r = self.region;
        let tile = self.tile;
        let (ry0, ry1) = (r.y0 as usize, r.y1 as usize);
        let Some(first_j) = (0..self.tiles_y).find(|&j| self.draw_tiles[j] != 0) else {
            return;
        };
        let last_j = (0..self.tiles_y).rfind(|&j| self.draw_tiles[j] != 0).unwrap_or(first_j);
        let ntiles: u32 = (first_j..=last_j).map(|j| self.draw_tiles[j].count_ones()).sum();
        let ctx = TileCtx {
            frame,
            bg: &self.bg_region,
            region: r,
            tile,
            tiles_x: self.tiles_x,
            stride,
            draw: &self.draw_tiles,
            cur: &self.cur_tiles,
            tri_bins: &self.tri_bins,
            line_bins: &self.line_bins,
            avx2: has_avx2_fma(),
        };
        if ntiles < SERIAL_TILES {
            let y0 = ry0 + first_j * tile;
            let y1 = (ry0 + (last_j + 1) * tile).min(ry1);
            ctx.draw_band(first_j, last_j + 1, y0, &mut dst[y0 * stride..y1 * stride]);
            return;
        }
        // Group active tile rows into small contiguous chunks (~3 tile rows each) so 4 workers
        // get smooth dynamic work-stealing load balance with ~3x fewer mutex operations than 1-row jobs.
        let active_rows = last_j - first_j + 1;
        let chunk_rows = if active_rows > 16 { 3 } else if active_rows > 8 { 2 } else { 1 };
        let mut groups: Vec<(usize, usize)> = Vec::with_capacity(active_rows.div_ceil(chunk_rows));
        let mut j = first_j;
        while j <= last_j {
            let je = (j + chunk_rows).min(last_j + 1);
            if (j..je).any(|r_idx| self.draw_tiles[r_idx] != 0) {
                groups.push((j, je));
            }
            j = je;
        }
        let spans: Vec<(usize, usize)> = groups
            .iter()
            .map(|&(ja, jb)| (ry0 + ja * tile, (ry0 + jb * tile).min(ry1)))
            .collect();
        let bands = split_rows(&mut dst[..ry1 * stride], stride, &spans);
        let job = |i: usize| {
            let mut g = lock(&bands[i]);
            let (y0, _, ref mut chunk) = *g;
            let (ja, jb) = groups[i];
            ctx.draw_band(ja, jb, y0, chunk);
        };
        if bands.len() == 1 {
            job(0);
        } else {
            poly_pool().run(bands.len(), &job);
        }
    }
}

#[cfg(test)]
impl PolyhedraEngine {
    /// The solid the cycle is resting on at `phase` (`None` mid-morph).
    pub fn solid_at(phase: f32) -> Option<Solid> {
        shape_at(cycle_pos(phase)).2
    }

    /// A phase in the middle of the (last) dwell on `solid`.
    pub fn phase_of(solid: Solid) -> f32 {
        let tl = timeline();
        let total: f64 = tl.iter().map(|s| s.0).sum();
        let mut t = 0.0;
        let mut best = 0.0;
        for &(secs, from, to) in tl {
            if from == to && from.solid == solid {
                best = t + secs * 0.5;
            }
            t += secs;
        }
        (best / total * CYCLE) as f32
    }

    /// Screen region every frame of this size is drawn into.
    pub fn region_for(w: u32, h: u32) -> DirtyRect {
        View::new(w, h).region(w, h)
    }
}

fn smoothstep(e0: f64, e1: f64, x: f64) -> f64 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Faceted titanium: dark base lit by a key light, a fill light, a fresnel rim in the glow colour,
/// a back rim and a sharp specular glint (Cyan Ice: violet fill, cyan fresnel, warm gold rim).
fn shade(pal: &PolyPalette, n: V3, v: V3, key: V3, fill: V3, back: V3) -> u32 {
    let (dark, light) = (pal.dark, pal.light);
    let d1 = dot(n, key).max(0.0);
    let d2 = dot(n, fill).max(0.0);
    let h = normalize(add(key, v));
    let spec = dot(n, h).max(0.0).powi(64) * 0.16;
    let fres = (1.0 - dot(n, v).clamp(0.0, 1.0)).powi(3);
    let rim = dot(n, back).max(0.0).powi(2);
    let mut c = [0.0; 3];
    for k in 0..3 {
        let base = dark[k] + (light[k] - dark[k]) * d1;
        let lit = base * (0.75 + 0.9 * d1);
        let spec_c = pal.spec[k];
        let cyan = pal.fres[k];
        let gold = pal.rim[k];
        let violet = pal.fill[k];
        c[k] = lit + spec_c * spec + cyan * fres * 0.20 + gold * rim * 0.09 + violet * d2 * 0.10;
    }
    let ch = |v: f64| (v.round().clamp(0.0, 255.0)) as u32;
    0xFF00_0000 | (ch(c[0]) << 16) | (ch(c[1]) << 8) | ch(c[2])
}

/// Runtime check for x86-64 AVX2 + FMA (cached once; zero cost per frame).
#[inline]
fn has_avx2_fma() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        static HAS: OnceLock<bool> = OnceLock::new();
        *HAS.get_or_init(|| std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma"))
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Read-only state shared by the tile-row jobs of one frame.
struct TileCtx<'a> {
    frame: &'a Frame,
    bg: &'a [u8],
    region: DirtyRect,
    tile: usize,
    tiles_x: usize,
    stride: usize,
    draw: &'a [u128],
    cur: &'a [u128],
    tri_bins: &'a [Vec<u32>],
    line_bins: &'a [Vec<u32>],
    avx2: bool,
}

/// One tile `[x0, x1) × [y0, y1)` of a tile-row band whose surface rows (full stride) start at
/// row `y0`, and the tile's depth buffer (`tile` px per row).
struct TilePx<'a> {
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
    stride: usize,
    rows: &'a mut [u8],
    z: &'a mut [u16],
    zw: usize,
}

impl TilePx<'_> {
    #[inline]
    fn zi(&self, x: usize, y: usize) -> usize {
        (y - self.y0) * self.zw + x - self.x0
    }
}

/// Per-tile visibility classification of a line against the tile's facet depth range.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TileVis {
    /// Every pixel in the tile is guaranteed visible (no facets, or line nearer than tile's min z).
    AllVisible,
    /// Every pixel in the tile is guaranteed occluded by a nearer front facet.
    AllHidden,
    /// Per-pixel z-test required.
    Mixed,
}

/// Half-diagonal of a standard 32 × 32 tile (`sqrt(16^2 + 16^2)`).
const TILE_HALF_DIAG: f32 = 22.627_417;

/// Quick tile-centre distance reject: if the tile's bounding circle `(cx, cy, r_tile)` is
/// farther than `reach` from segment `l`, no pixel in the tile can be hit.
#[inline(always)]
fn tile_reject_line(b: &TilePx<'_>, l: &RLine, k: &LineK, reach: f32) -> bool {
    let tw = b.x1 - b.x0;
    let th = b.y1 - b.y0;
    let cx = b.x0 as f32 + 0.5 * tw as f32;
    let cy = b.y0 as f32 + 0.5 * th as f32;
    let px = cx - l.x0;
    let py = cy - l.y0;
    let t = ((px * k.dx + py * k.dy) * k.inv_len2).clamp(0.0, 1.0);
    let ex = px - k.dx * t;
    let ey = py - k.dy * t;
    let r_tile = if tw <= TILE && th <= TILE {
        TILE_HALF_DIAG
    } else {
        let hw = 0.5 * tw as f32;
        let hh = 0.5 * th as f32;
        (hw * hw + hh * hh).sqrt()
    };
    let lim = r_tile + reach + 0.5;
    ex * ex + ey * ey > lim * lim
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn tile_z_bounds_avx2(z: &[u16], tw: usize, zw: usize, rows: usize) -> (u16, u16) {
    use std::arch::x86_64::*;
    if tw == TILE && zw == TILE && z.len() >= rows * TILE {
        let mut vmin = _mm256_set1_epi16(Z_EMPTY as i16);
        let mut vmax = _mm256_setzero_si256();
        let ptr = z.as_ptr() as *const __m256i;
        for i in 0..rows * 2 {
            // SAFETY: `z.len() >= rows * 32`, so `i < rows * 2` reads 16 `u16`s in bounds.
            let v = unsafe { _mm256_loadu_si256(ptr.add(i)) };
            vmin = _mm256_min_epu16(vmin, v);
            vmax = _mm256_max_epu16(vmax, v);
        }
        let mut lo_arr = [0u16; 16];
        let mut hi_arr = [0u16; 16];
        // SAFETY: stack arrays hold 16 `u16`s = 32 bytes.
        unsafe {
            _mm256_storeu_si256(lo_arr.as_mut_ptr() as *mut __m256i, vmin);
            _mm256_storeu_si256(hi_arr.as_mut_ptr() as *mut __m256i, vmax);
        }
        let mut z_min = Z_EMPTY;
        let mut z_max = 0u16;
        for i in 0..16 {
            z_min = z_min.min(lo_arr[i]);
            z_max = z_max.max(hi_arr[i]);
        }
        return (z_min, z_max);
    }
    let mut z_min = Z_EMPTY;
    let mut z_max = 0u16;
    for r in 0..rows {
        for &zv in &z[r * zw..r * zw + tw] {
            z_min = z_min.min(zv);
            z_max = z_max.max(zv);
        }
    }
    (z_min, z_max)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn facet_unchecked_avx2(b: &mut TilePx<'_>, t: &RTri, spans: &[[i32; 2]]) {
    use std::arch::x86_64::*;
    let qa_v = _mm256_set1_ps(t.qa);
    let zero = _mm256_setzero_ps();
    let zmax_v = _mm256_set1_ps(f32::from(Z_EMPTY - 1));
    let lane8 = _mm256_setr_ps(0.5, 1.5, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5);
    let col_v = _mm256_set1_epi32(t.col as i32);

    for (r, &[sa, sb]) in spans.iter().enumerate() {
        let y = b.y0 + r;
        let xa = sa.max(b.x0 as i32) as usize;
        let xb = sb.min(b.x1 as i32).max(0) as usize;
        if xa >= xb {
            continue;
        }
        let yc = y as f32 + 0.5;
        let qy = t.qb * yc + t.qc;
        let qy_v = _mm256_set1_ps(qy);
        let zrow = b.zi(xa, y);
        let prow = (y - b.y0) * b.stride;
        let n = xb - xa;
        let mut i = 0usize;
        while i + 8 <= n {
            let x_v = _mm256_add_ps(_mm256_set1_ps((xa + i) as f32), lane8);
            let qf = _mm256_min_ps(_mm256_max_ps(_mm256_fmadd_ps(qa_v, x_v, qy_v), zero), zmax_v);
            let qi = _mm256_cvttps_epi32(qf);
            let q16 = _mm_packus_epi32(_mm256_castsi256_si128(qi), _mm256_extracti128_si256::<1>(qi));
            // SAFETY: `i + 8 <= n`, so both `z` (8 u16s) and `rows` (32 bytes) are in bounds.
            unsafe {
                _mm_storeu_si128(b.z.as_mut_ptr().add(zrow + i) as *mut __m128i, q16);
                _mm256_storeu_si256(b.rows.as_mut_ptr().add(prow + (xa + i) * 4) as *mut __m256i, col_v);
            }
            i += 8;
        }
        if i < n {
            let bytes = t.col.to_le_bytes();
            while i < n {
                let x = xa + i;
                b.z[zrow + i] = to_i32_in_range((t.qa * (x as f32 + 0.5) + qy).max(0.0).min(f32::from(Z_EMPTY - 1))) as u16;
                let o = prow + x * 4;
                b.rows[o..o + 4].copy_from_slice(&bytes);
                i += 1;
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn facet_avx2(b: &mut TilePx<'_>, t: &RTri, spans: &[[i32; 2]]) {
    use std::arch::x86_64::*;
    let qa_v = _mm256_set1_ps(t.qa);
    let zero = _mm256_setzero_ps();
    let zmax_v = _mm256_set1_ps(f32::from(Z_EMPTY - 1));
    let lane8 = _mm256_setr_ps(0.5, 1.5, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5);
    let col_v = _mm256_set1_epi32(t.col as i32);

    for (r, &[sa, sb]) in spans.iter().enumerate() {
        let y = b.y0 + r;
        let xa = sa.max(b.x0 as i32) as usize;
        let xb = sb.min(b.x1 as i32).max(0) as usize;
        if xa >= xb {
            continue;
        }
        let yc = y as f32 + 0.5;
        let qy = t.qb * yc + t.qc;
        let qy_v = _mm256_set1_ps(qy);
        let zrow = b.zi(xa, y);
        let prow = (y - b.y0) * b.stride;
        let n = xb - xa;
        let mut i = 0usize;
        while i + 8 <= n {
            let x_v = _mm256_add_ps(_mm256_set1_ps((xa + i) as f32), lane8);
            let qf = _mm256_min_ps(_mm256_max_ps(_mm256_fmadd_ps(qa_v, x_v, qy_v), zero), zmax_v);
            let qi = _mm256_cvttps_epi32(qf);
            let q16 = _mm_packus_epi32(_mm256_castsi256_si128(qi), _mm256_extracti128_si256::<1>(qi));
            // SAFETY: `i + 8 <= n`, so `z` (8 u16s) and `rows` (32 bytes) are in bounds.
            unsafe {
                let zptr = b.z.as_mut_ptr().add(zrow + i) as *mut __m128i;
                let zp16 = _mm_loadu_si128(zptr);
                let zp32 = _mm256_cvtepu16_epi32(zp16);
                let mask = _mm256_cmpgt_epi32(zp32, qi);
                if _mm256_movemask_epi8(mask) != 0 {
                    _mm_storeu_si128(zptr, _mm_min_epu16(zp16, q16));
                    let pptr = b.rows.as_mut_ptr().add(prow + (xa + i) * 4) as *mut __m256i;
                    let old_px = _mm256_loadu_si256(pptr);
                    _mm256_storeu_si256(pptr, _mm256_blendv_epi8(old_px, col_v, mask));
                }
            }
            i += 8;
        }
        if i < n {
            let bytes = t.col.to_le_bytes();
            while i < n {
                let x = xa + i;
                let qi = to_i32_in_range((t.qa * (x as f32 + 0.5) + qy).max(0.0).min(f32::from(Z_EMPTY - 1)));
                if qi < i32::from(b.z[zrow + i]) {
                    b.z[zrow + i] = qi as u16;
                    let o = prow + x * 4;
                    b.rows[o..o + 4].copy_from_slice(&bytes);
                }
                i += 1;
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn line_core_only_avx2(b: &mut TilePx<'_>, l: &RLine, k: &LineK, core_r: f32, vis: TileVis) {
    use std::arch::x86_64::*;
    if vis == TileVis::AllHidden && l.hidden <= 0.0 {
        return;
    }
    let reach = core_r + 0.5;
    let (minx, maxx) = (l.x0.min(l.x1) - reach, l.x0.max(l.x1) + reach);
    let (miny, maxy) = (l.y0.min(l.y1) - reach, l.y0.max(l.y1) + reach);
    if maxy < b.y0 as f32 || miny >= b.y1 as f32 || maxx < b.x0 as f32 || minx >= b.x1 as f32 {
        return;
    }
    if tile_reject_line(b, l, k, reach) {
        return;
    }
    if b.x1 - b.x0 < 8 {
        line_core_only(b, l, k, core_r, vis);
        return;
    }
    let ya = floor_i(miny - 0.5).max(b.y0 as i32) as usize;
    let yb = ceil_i(maxy + 0.5).min(b.y1 as i32).max(0) as usize;
    let c_scale = if vis == TileVis::AllHidden { l.hidden } else { 1.0 };

    let zero = _mm256_setzero_ps();
    let one = _mm256_set1_ps(1.0);
    let eps = _mm256_set1_ps(1e-12);
    let c255 = _mm256_set1_ps(255.0);
    let lane8 = _mm256_setr_ps(0.5, 1.5, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5);
    let lane8_i = _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7);
    let dx_v = _mm256_set1_ps(k.dx);
    let dy_v = _mm256_set1_ps(k.dy);
    let inv_len2_v = _mm256_set1_ps(k.inv_len2);
    let core_r_v = _mm256_set1_ps(core_r);
    let core_r2_v = _mm256_set1_ps(core_r * core_r);
    let c0_v = _mm256_set1_ps(l.core[0] * c_scale);
    let c1_v = _mm256_set1_ps(l.core[1] * c_scale);
    let c2_v = _mm256_set1_ps(l.core[2] * c_scale);
    let hidden_v = _mm256_set1_ps(l.hidden);
    let zt0_v = _mm256_set1_ps(k.zt0);
    let dzt_v = _mm256_set1_ps(k.dzt);
    let z_empty_v = _mm256_set1_epi32(i32::from(Z_EMPTY));

    for y in ya..yb.max(ya) {
        let yc = y as f32 + 0.5;
        let (mut lo, mut hi) = (minx, maxx);
        if let Some((dx_dy, half)) = k.slope_core {
            let xl = l.x0 + (yc - l.y0) * dx_dy;
            lo = lo.max(xl - half);
            hi = hi.min(xl + half);
        }
        let xa = floor_i(lo - 0.5).max(b.x0 as i32) as usize;
        let xb = ceil_i(hi + 0.5).min(b.x1 as i32).max(0) as usize;
        if xa >= xb {
            continue;
        }
        let ey0 = yc - l.y0;
        let ey0_v = _mm256_set1_ps(ey0);
        let ty_v = _mm256_set1_ps(ey0 * k.dy);
        let prow = (y - b.y0) * b.stride;
        let xb_v = _mm256_set1_epi32(xb as i32);

        let mut x = xa;
        loop {
            let xw = x.min(b.x1 - 8);
            let x_v = _mm256_set1_epi32(x as i32);
            let x_idx = _mm256_add_epi32(_mm256_set1_epi32(xw as i32), lane8_i);
            let in_span = _mm256_castsi256_ps(_mm256_andnot_si256(
                _mm256_cmpgt_epi32(x_v, x_idx),
                _mm256_cmpgt_epi32(xb_v, x_idx),
            ));
            let exl = _mm256_add_ps(_mm256_set1_ps(xw as f32 - l.x0), lane8);
            let t_raw = _mm256_mul_ps(_mm256_fmadd_ps(exl, dx_v, ty_v), inv_len2_v);
            let t = _mm256_min_ps(_mm256_max_ps(t_raw, zero), one);
            let ex = _mm256_fnmadd_ps(dx_v, t, exl);
            let ey = _mm256_fnmadd_ps(dy_v, t, ey0_v);
            let d2 = _mm256_fmadd_ps(ex, ex, _mm256_mul_ps(ey, ey));
            let mut inside = _mm256_and_ps(_mm256_cmp_ps::<_CMP_LT_OQ>(d2, core_r2_v), in_span);
            if l.open_end {
                inside = _mm256_and_ps(inside, _mm256_cmp_ps::<_CMP_LT_OQ>(t_raw, one));
            }
            if _mm256_movemask_ps(inside) != 0 {
                let d = _mm256_mul_ps(d2, _mm256_rsqrt_ps(_mm256_max_ps(d2, eps)));
                let core_in = _mm256_and_ps(_mm256_min_ps(_mm256_max_ps(_mm256_sub_ps(core_r_v, d), zero), one), inside);
                let wc = if vis != TileVis::Mixed {
                    core_in
                } else {
                    // SAFETY: `xw + 8 <= b.x1`, so 8 `u16`s from `b.z` are in bounds.
                    let zq16 = unsafe { _mm_loadu_si128(b.z.as_ptr().add(b.zi(xw, y)) as *const __m128i) };
                    let zq32 = _mm256_cvtepu16_epi32(zq16);
                    let is_empty = _mm256_castsi256_ps(_mm256_cmpeq_epi32(zq32, z_empty_v));
                    let zq_f = _mm256_cvtepi32_ps(zq32);
                    let z_th = _mm256_fmadd_ps(dzt_v, t, zt0_v);
                    let vis_m = _mm256_or_ps(is_empty, _mm256_cmp_ps::<_CMP_GE_OQ>(zq_f, z_th));
                    _mm256_blendv_ps(_mm256_mul_ps(core_in, hidden_v), core_in, vis_m)
                };
                let ar = _mm256_min_ps(_mm256_mul_ps(c0_v, wc), c255);
                let ag = _mm256_min_ps(_mm256_mul_ps(c1_v, wc), c255);
                let ab = _mm256_min_ps(_mm256_mul_ps(c2_v, wc), c255);
                let add_v = _mm256_or_si256(
                    _mm256_or_si256(_mm256_slli_epi32::<16>(_mm256_cvttps_epi32(ar)), _mm256_slli_epi32::<8>(_mm256_cvttps_epi32(ag))),
                    _mm256_cvttps_epi32(ab),
                );
                // SAFETY: `xw + 8 <= b.x1`, so 32 bytes at `prow + xw * 4` are in bounds.
                unsafe {
                    let ptr = b.rows.as_mut_ptr().add(prow + xw * 4) as *mut __m256i;
                    _mm256_storeu_si256(ptr, _mm256_adds_epu8(_mm256_loadu_si256(ptr), add_v));
                }
            }
            if x + 8 >= xb {
                break;
            }
            x += 8;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn line_glow_avx2(b: &mut TilePx<'_>, l: &RLine, k: &LineK, frame: &Frame, vis: TileVis) {
    use std::arch::x86_64::*;
    let reach = l.reach;
    let (minx, maxx) = (l.x0.min(l.x1) - reach, l.x0.max(l.x1) + reach);
    let (miny, maxy) = (l.y0.min(l.y1) - reach, l.y0.max(l.y1) + reach);
    if maxy < b.y0 as f32 || miny >= b.y1 as f32 || maxx < b.x0 as f32 || minx >= b.x1 as f32 {
        return;
    }
    if tile_reject_line(b, l, k, reach) {
        return;
    }
    if b.x1 - b.x0 < 8 {
        line_scalar_glow(b, l, k, frame, vis);
        return;
    }
    let core_r = frame.hw + 0.5;
    let inv_glow = 1.0 / frame.glow_r;
    let ya = floor_i(miny - 0.5).max(b.y0 as i32) as usize;
    let yb = ceil_i(maxy + 0.5).min(b.y1 as i32).max(0) as usize;

    let zero = _mm256_setzero_ps();
    let one = _mm256_set1_ps(1.0);
    let eps = _mm256_set1_ps(1e-12);
    let c255 = _mm256_set1_ps(255.0);
    let lane8 = _mm256_setr_ps(0.5, 1.5, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5);
    let lane8_i = _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7);
    let dx_v = _mm256_set1_ps(k.dx);
    let dy_v = _mm256_set1_ps(k.dy);
    let inv_len2_v = _mm256_set1_ps(k.inv_len2);
    let reach2_v = _mm256_set1_ps(k.reach2);
    let core_r_v = _mm256_set1_ps(core_r);
    let core_r2_v = _mm256_set1_ps(core_r * core_r);
    let inv_glow_v = _mm256_set1_ps(inv_glow);
    let c0_v = _mm256_set1_ps(l.core[0]);
    let c1_v = _mm256_set1_ps(l.core[1]);
    let c2_v = _mm256_set1_ps(l.core[2]);
    let g0_v = _mm256_set1_ps(l.glow[0]);
    let g1_v = _mm256_set1_ps(l.glow[1]);
    let g2_v = _mm256_set1_ps(l.glow[2]);
    let hidden_v = _mm256_set1_ps(l.hidden);
    let zt0_v = _mm256_set1_ps(k.zt0);
    let dzt_v = _mm256_set1_ps(k.dzt);
    let z_empty_v = _mm256_set1_epi32(i32::from(Z_EMPTY));

    for y in ya..yb.max(ya) {
        let yc = y as f32 + 0.5;
        let (mut lo, mut hi) = (minx, maxx);
        if let Some((dx_dy, half)) = k.slope {
            let xl = l.x0 + (yc - l.y0) * dx_dy;
            lo = lo.max(xl - half);
            hi = hi.min(xl + half);
        }
        let xa = floor_i(lo - 0.5).max(b.x0 as i32) as usize;
        let xb = ceil_i(hi + 0.5).min(b.x1 as i32).max(0) as usize;
        if xa >= xb {
            continue;
        }
        let ey0 = yc - l.y0;
        let ey0_v = _mm256_set1_ps(ey0);
        let ty_v = _mm256_set1_ps(ey0 * k.dy);
        let prow = (y - b.y0) * b.stride;
        let xb_v = _mm256_set1_epi32(xb as i32);
        let mut x = xa;

        if vis == TileVis::AllVisible {
            loop {
                let is_tail = x + 8 > xb;
                let xw = if is_tail { x.min(b.x1 - 8) } else { x };
                let exl = _mm256_add_ps(_mm256_set1_ps(xw as f32 - l.x0), lane8);
                let t_raw = _mm256_mul_ps(_mm256_fmadd_ps(exl, dx_v, ty_v), inv_len2_v);
                let t = _mm256_min_ps(_mm256_max_ps(t_raw, zero), one);
                let ex = _mm256_fnmadd_ps(dx_v, t, exl);
                let ey = _mm256_fnmadd_ps(dy_v, t, ey0_v);
                let d2 = _mm256_fmadd_ps(ex, ex, _mm256_mul_ps(ey, ey));
                let mut inside = _mm256_cmp_ps::<_CMP_LT_OQ>(d2, reach2_v);
                if l.open_end {
                    inside = _mm256_and_ps(inside, _mm256_cmp_ps::<_CMP_LT_OQ>(t_raw, one));
                }
                if is_tail {
                    let x_v = _mm256_set1_epi32(x as i32);
                    let x_idx = _mm256_add_epi32(_mm256_set1_epi32(xw as i32), lane8_i);
                    let in_span = _mm256_castsi256_ps(_mm256_andnot_si256(
                        _mm256_cmpgt_epi32(x_v, x_idx),
                        _mm256_cmpgt_epi32(xb_v, x_idx),
                    ));
                    inside = _mm256_and_ps(inside, in_span);
                }
                if _mm256_movemask_ps(inside) != 0 {
                    let d = _mm256_mul_ps(d2, _mm256_rsqrt_ps(_mm256_max_ps(d2, eps)));
                    let core = _mm256_min_ps(_mm256_max_ps(_mm256_sub_ps(core_r_v, d), zero), one);
                    let g = _mm256_max_ps(_mm256_fnmadd_ps(d, inv_glow_v, one), zero);
                    let wc = _mm256_and_ps(core, inside);
                    let wg = _mm256_and_ps(_mm256_mul_ps(g, g), inside);
                    let ar = _mm256_min_ps(_mm256_fmadd_ps(c0_v, wc, _mm256_mul_ps(g0_v, wg)), c255);
                    let ag = _mm256_min_ps(_mm256_fmadd_ps(c1_v, wc, _mm256_mul_ps(g1_v, wg)), c255);
                    let ab = _mm256_min_ps(_mm256_fmadd_ps(c2_v, wc, _mm256_mul_ps(g2_v, wg)), c255);
                    let add_v = _mm256_or_si256(
                        _mm256_or_si256(_mm256_slli_epi32::<16>(_mm256_cvttps_epi32(ar)), _mm256_slli_epi32::<8>(_mm256_cvttps_epi32(ag))),
                        _mm256_cvttps_epi32(ab),
                    );
                    // SAFETY: `xw + 8 <= b.x1`, so 32 bytes at `prow + xw * 4` are in bounds.
                    unsafe {
                        let ptr = b.rows.as_mut_ptr().add(prow + xw * 4) as *mut __m256i;
                        _mm256_storeu_si256(ptr, _mm256_adds_epu8(_mm256_loadu_si256(ptr), add_v));
                    }
                }
                if x + 8 >= xb {
                    break;
                }
                x += 8;
            }
        } else {
            loop {
                let is_tail = x + 8 > xb;
                let xw = if is_tail { x.min(b.x1 - 8) } else { x };
                let exl = _mm256_add_ps(_mm256_set1_ps(xw as f32 - l.x0), lane8);
                let t_raw = _mm256_mul_ps(_mm256_fmadd_ps(exl, dx_v, ty_v), inv_len2_v);
                let t = _mm256_min_ps(_mm256_max_ps(t_raw, zero), one);
                let ex = _mm256_fnmadd_ps(dx_v, t, exl);
                let ey = _mm256_fnmadd_ps(dy_v, t, ey0_v);
                let d2 = _mm256_fmadd_ps(ex, ex, _mm256_mul_ps(ey, ey));
                let mut inside = _mm256_cmp_ps::<_CMP_LT_OQ>(d2, reach2_v);
                if l.open_end {
                    inside = _mm256_and_ps(inside, _mm256_cmp_ps::<_CMP_LT_OQ>(t_raw, one));
                }
                if is_tail {
                    let x_v = _mm256_set1_epi32(x as i32);
                    let x_idx = _mm256_add_epi32(_mm256_set1_epi32(xw as i32), lane8_i);
                    let in_span = _mm256_castsi256_ps(_mm256_andnot_si256(
                        _mm256_cmpgt_epi32(x_v, x_idx),
                        _mm256_cmpgt_epi32(xb_v, x_idx),
                    ));
                    inside = _mm256_and_ps(inside, in_span);
                }
                if _mm256_movemask_ps(inside) != 0 {
                    // SAFETY: `xw + 8 <= b.x1`, so 8 `u16`s from `b.z` are in bounds.
                    let zq16 = unsafe { _mm_loadu_si128(b.z.as_ptr().add(b.zi(xw, y)) as *const __m128i) };
                    let zq32 = _mm256_cvtepu16_epi32(zq16);
                    let is_empty = _mm256_castsi256_ps(_mm256_cmpeq_epi32(zq32, z_empty_v));
                    let zq_f = _mm256_cvtepi32_ps(zq32);
                    let z_th = _mm256_fmadd_ps(dzt_v, t, zt0_v);
                    let vis_m = _mm256_or_ps(is_empty, _mm256_cmp_ps::<_CMP_GE_OQ>(zq_f, z_th));
                    let any_active = _mm256_and_ps(inside, _mm256_or_ps(vis_m, _mm256_cmp_ps::<_CMP_LT_OQ>(d2, core_r2_v)));
                    if _mm256_movemask_ps(any_active) != 0 {
                        let d = _mm256_mul_ps(d2, _mm256_rsqrt_ps(_mm256_max_ps(d2, eps)));
                        let core_in = _mm256_and_ps(_mm256_min_ps(_mm256_max_ps(_mm256_sub_ps(core_r_v, d), zero), one), inside);
                        let wc = _mm256_blendv_ps(_mm256_mul_ps(core_in, hidden_v), core_in, vis_m);
                        let g = _mm256_max_ps(_mm256_fnmadd_ps(d, inv_glow_v, one), zero);
                        let wg = _mm256_and_ps(_mm256_and_ps(_mm256_mul_ps(g, g), inside), vis_m);
                        let ar = _mm256_min_ps(_mm256_fmadd_ps(c0_v, wc, _mm256_mul_ps(g0_v, wg)), c255);
                        let ag = _mm256_min_ps(_mm256_fmadd_ps(c1_v, wc, _mm256_mul_ps(g1_v, wg)), c255);
                        let ab = _mm256_min_ps(_mm256_fmadd_ps(c2_v, wc, _mm256_mul_ps(g2_v, wg)), c255);
                        let add_v = _mm256_or_si256(
                            _mm256_or_si256(_mm256_slli_epi32::<16>(_mm256_cvttps_epi32(ar)), _mm256_slli_epi32::<8>(_mm256_cvttps_epi32(ag))),
                            _mm256_cvttps_epi32(ab),
                        );
                        // SAFETY: `xw + 8 <= b.x1`, so 32 bytes at `prow + xw * 4` are in bounds.
                        unsafe {
                            let ptr = b.rows.as_mut_ptr().add(prow + xw * 4) as *mut __m256i;
                            _mm256_storeu_si256(ptr, _mm256_adds_epu8(_mm256_loadu_si256(ptr), add_v));
                        }
                    }
                }
                if x + 8 >= xb {
                    break;
                }
                x += 8;
            }
        }
    }
}

impl TileCtx<'_> {
    fn draw_band(&self, ja: usize, jb: usize, band_y0: usize, chunk: &mut [u8]) {
        let mut z_stack = [Z_EMPTY; TILE * TILE];
        let mut z_heap = Vec::new();
        let z: &mut [u16] = if self.tile == TILE {
            &mut z_stack
        } else {
            z_heap.resize(self.tile * self.tile, Z_EMPTY);
            &mut z_heap
        };
        let (rx0, rx1, ry0, ry1) = (
            self.region.x0 as usize,
            self.region.x1 as usize,
            self.region.y0 as usize,
            self.region.y1 as usize,
        );
        let rw = rx1 - rx0;
        let mut span_slot = vec![u32::MAX; self.frame.tris.len()];
        let mut spans: Vec<[i32; 2]> = Vec::new();
        let avx2 = self.avx2;

        for j in ja..jb {
            let draw_mask = self.draw[j];
            if draw_mask == 0 {
                continue;
            }
            let y0 = ry0 + j * self.tile;
            let y1 = (y0 + self.tile).min(ry1);
            let rows = y1 - y0;
            let row_chunk = &mut chunk[(y0 - band_y0) * self.stride..(y1 - band_y0) * self.stride];
            let active = draw_mask & self.cur[j];

            span_slot.fill(u32::MAX);
            spans.clear();

            // Pre-classify tiles that are 100% covered by a single convex front facet so we can
            // skip both backdrop memcpy and z-buffer clear on interior crystal tiles.
            let mut covered_mask = 0u128;
            let mut cover_tri = [u32::MAX; MAX_TILE_COLS];
            if active != 0 {
                let mut m = active;
                while m != 0 {
                    let c = m.trailing_zeros() as usize;
                    m &= m - 1;
                    let bin = j * self.tiles_x + c;
                    let tris = &self.tri_bins[bin];
                    if tris.is_empty() {
                        continue;
                    }
                    let x0i = (rx0 + c * self.tile) as i32;
                    let x1i = ((rx0 + (c + 1) * self.tile).min(rx1)) as i32;
                    for &ti in tris {
                        let tri = &self.frame.tris[ti as usize];
                        let slot = &mut span_slot[ti as usize];
                        if *slot == u32::MAX {
                            *slot = (spans.len() / rows) as u32;
                            spans.extend((y0..y1).map(|y| facet_span(tri, y)));
                        }
                        let at = *slot as usize * rows;
                        let s_top = spans[at];
                        let s_bot = spans[at + rows - 1];
                        if s_top[0] <= x0i && s_top[1] >= x1i && s_bot[0] <= x0i && s_bot[1] >= x1i {
                            covered_mask |= 1u128 << c;
                            cover_tri[c] = ti;
                            break;
                        }
                    }
                }
            }

            // 1. Wide contiguous backdrop (+ static cage silhouette ring) restore for uncovered tiles.
            let mut rest = draw_mask & !covered_mask;
            while rest != 0 {
                let c0 = rest.trailing_zeros() as usize;
                let run_len = (!(rest >> c0)).trailing_zeros().min(128 - c0 as u32) as usize;
                let c1 = c0 + run_len;
                rest &= !(low_bits(c1) & !low_bits(c0));
                let x0 = rx0 + c0 * self.tile;
                let x1 = (rx0 + c1 * self.tile).min(rx1);
                if x0 >= x1 {
                    continue;
                }
                let bytes = (x1 - x0) * 4;
                for y in y0..y1 {
                    let d = (y - y0) * self.stride + x0 * 4;
                    let s = ((y - ry0) * rw + (x0 - rx0)) * 4;
                    row_chunk[d..d + bytes].copy_from_slice(&self.bg[s..s + bytes]);
                }
            }

            if active == 0 {
                continue;
            }

            let mut m = active;
            while m != 0 {
                let c = m.trailing_zeros() as usize;
                m &= m - 1;
                let x0 = rx0 + c * self.tile;
                let x1 = (x0 + self.tile).min(rx1);
                if x0 >= x1 {
                    continue;
                }
                let bin = j * self.tiles_x + c;
                let tris = &self.tri_bins[bin];
                let lines = &self.line_bins[bin];
                let mut t = TilePx { x0, x1, y0, y1, stride: self.stride, rows: row_chunk, z, zw: self.tile };

                if tris.is_empty() {
                    // Facet-free tile (cage arcs / silhouette glow): skip 2 KB z-clear and z-tests!
                    for &i in lines {
                        if let Some(k) = &self.frame.line_k[i as usize] {
                            line(&mut t, &self.frame.lines[i as usize], k, self.frame, TileVis::AllVisible, avx2);
                        }
                    }
                    continue;
                }

                // 2. Depth clear (skipped when a single covering facet overwrites the whole tile) + facets.
                let z_len = rows * self.tile;
                let cov_ti = cover_tri[c];
                if cov_ti != u32::MAX {
                    let at = span_slot[cov_ti as usize] as usize * rows;
                    let cov_tri = &self.frame.tris[cov_ti as usize];
                    #[cfg(target_arch = "x86_64")]
                    if avx2 {
                        // SAFETY: `avx2` verified AVX2 + FMA support at runtime.
                        unsafe { facet_unchecked_avx2(&mut t, cov_tri, &spans[at..at + rows]) };
                    } else {
                        facet_unchecked(&mut t, cov_tri, &spans[at..at + rows]);
                    }
                    #[cfg(not(target_arch = "x86_64"))]
                    facet_unchecked(&mut t, cov_tri, &spans[at..at + rows]);

                    for &i in tris {
                        if i == cov_ti {
                            continue;
                        }
                        let tri = &self.frame.tris[i as usize];
                        let slot = &mut span_slot[i as usize];
                        if *slot == u32::MAX {
                            *slot = (spans.len() / rows) as u32;
                            spans.extend((y0..y1).map(|y| facet_span(tri, y)));
                        }
                        let at = *slot as usize * rows;
                        #[cfg(target_arch = "x86_64")]
                        if avx2 {
                            unsafe { facet_avx2(&mut t, tri, &spans[at..at + rows]) };
                        } else {
                            facet(&mut t, tri, &spans[at..at + rows]);
                        }
                        #[cfg(not(target_arch = "x86_64"))]
                        facet(&mut t, tri, &spans[at..at + rows]);
                    }
                } else {
                    t.z[..z_len].fill(Z_EMPTY);
                    let single_tri = tris.len() == 1;
                    for &i in tris {
                        let tri = &self.frame.tris[i as usize];
                        let slot = &mut span_slot[i as usize];
                        if *slot == u32::MAX {
                            *slot = (spans.len() / rows) as u32;
                            spans.extend((y0..y1).map(|y| facet_span(tri, y)));
                        }
                        let at = *slot as usize * rows;
                        #[cfg(target_arch = "x86_64")]
                        if avx2 {
                            if single_tri {
                                unsafe { facet_unchecked_avx2(&mut t, tri, &spans[at..at + rows]) };
                            } else {
                                unsafe { facet_avx2(&mut t, tri, &spans[at..at + rows]) };
                            }
                        } else if single_tri {
                            facet_unchecked(&mut t, tri, &spans[at..at + rows]);
                        } else {
                            facet(&mut t, tri, &spans[at..at + rows]);
                        }
                        #[cfg(not(target_arch = "x86_64"))]
                        if single_tri {
                            facet_unchecked(&mut t, tri, &spans[at..at + rows]);
                        } else {
                            facet(&mut t, tri, &spans[at..at + rows]);
                        }
                    }
                }
                if lines.is_empty() {
                    continue;
                }

                // 3. Tile depth bounds for fast AllVisible / AllHidden line classification.
                let tw = x1 - x0;
                #[cfg(target_arch = "x86_64")]
                let (z_min, z_max) = if avx2 {
                    unsafe { tile_z_bounds_avx2(t.z, tw, self.tile, rows) }
                } else {
                    let (mut mn, mut mx) = (Z_EMPTY, 0u16);
                    for r in 0..rows {
                        for &zv in &t.z[r * self.tile..r * self.tile + tw] {
                            mn = mn.min(zv);
                            mx = mx.max(zv);
                        }
                    }
                    (mn, mx)
                };
                #[cfg(not(target_arch = "x86_64"))]
                let (z_min, z_max) = {
                    let (mut mn, mut mx) = (Z_EMPTY, 0u16);
                    for r in 0..rows {
                        for &zv in &t.z[r * self.tile..r * self.tile + tw] {
                            mn = mn.min(zv);
                            mx = mx.max(zv);
                        }
                    }
                    (mn, mx)
                };
                let z_min_f = f32::from(z_min);
                let z_max_f = f32::from(z_max);
                let tile_full = cov_ti != u32::MAX || z_max < Z_EMPTY;

                for &i in lines {
                    if let Some(k) = &self.frame.line_k[i as usize] {
                        let vis = if z_min_f >= k.zt_hi + 0.5 {
                            TileVis::AllVisible
                        } else if tile_full && z_max_f < k.zt_lo - 0.5 {
                            TileVis::AllHidden
                        } else {
                            TileVis::Mixed
                        };
                        line(&mut t, &self.frame.lines[i as usize], k, self.frame, vis, avx2);
                    }
                }
            }
        }
    }
}

/// Cage silhouette ring (anti-aliased circle, additive) into `buf` (rows of `stride` bytes whose
/// pixel `(0, 0)` is screen `origin`), clipped to `xs × ys`.
fn draw_ring(
    buf: &mut [u8],
    stride: usize,
    origin: (usize, usize),
    xs: (usize, usize),
    ys: (usize, usize),
    ring: (f32, f32, f32, f32, [f32; 3]),
) {
    let (cx, cy, rr, hw, col) = ring;
    let outer = rr + hw + 1.0;
    let inner = (rr - hw - 1.0).max(0.0);
    for y in ys.0..ys.1 {
        let dy = y as f32 + 0.5 - cy;
        if dy.abs() >= outer {
            continue;
        }
        let xo = (outer * outer - dy * dy).sqrt();
        let xi = if dy.abs() < inner { (inner * inner - dy * dy).sqrt() } else { 0.0 };
        for (lo, hi) in [(cx - xo, cx - xi), (cx + xi, cx + xo)] {
            let xa = ((lo - 0.5).floor().max(xs.0 as f32)) as usize;
            let xb = ((hi + 0.5).ceil().min(xs.1 as f32)) as usize;
            for x in xa..xb {
                let dx = x as f32 + 0.5 - cx;
                let d = (dx * dx + dy * dy).sqrt();
                let a = (hw + 0.5 - (d - rr).abs()).clamp(0.0, 1.0);
                if a > 0.0 {
                    let off = (y - origin.1) * stride + (x - origin.0) * 4;
                    add_rgb(&mut buf[off..off + 3], col, a);
                }
            }
        }
    }
}

/// Additive BGR blend of `rgb · a`, saturating at 255.
#[inline]
fn add_rgb(px: &mut [u8], rgb: [f32; 3], a: f32) {
    for (k, ch) in [2usize, 1, 0].into_iter().enumerate() {
        let v = f32::from(px[k]) + rgb[ch] * a;
        px[k] = v.min(255.0) as u8;
    }
}

/// `v.floor()` / `v.ceil()` as integers without a libm call (baseline x86-64 has no rounding
/// instruction); exact for every value a screen coordinate takes.
#[inline]
fn floor_i(v: f32) -> i32 {
    let i = v as i32;
    i - i32::from(i as f32 > v)
}

#[inline]
fn ceil_i(v: f32) -> i32 {
    let i = v as i32;
    i + i32::from((i as f32) < v)
}

/// Truncate `v` (already clamped into `0.0..=65535.0` with `max` / `min`, which also map NaN to
/// the lower bound) to an integer: the same value as `v as i32`, without the saturation checks
/// that keep the pixel loops from vectorising.
#[inline(always)]
fn to_i32_in_range(v: f32) -> i32 {
    debug_assert!((0.0..=65535.0).contains(&v));
    // SAFETY: every caller clamps `v` into 0..=65535 (finite, representable in i32).
    unsafe { v.to_int_unchecked::<i32>() }
}

/// Pixel-centre offsets of the lanes of a row chunk.
const LANE_X: [f32; TILE] = {
    let mut a = [0.0f32; TILE];
    let mut i = 0;
    while i < TILE {
        a[i] = i as f32 + 0.5;
        i += 1;
    }
    a
};

/// Exact scanline spans at pixel centres, depth-tested in quantised depth (branch-free lanes).
/// Unclipped pixel span `[xa, xb)` of facet `t` on row `y` (pixel centres inside; empty when
/// `xa >= xb`).
fn facet_span(t: &RTri, y: usize) -> [i32; 2] {
    let yc = y as f32 + 0.5;
    if yc < t.y0 || yc > t.y1 {
        return [0, 0];
    }
    let mut xl = f32::MAX;
    let mut xr = f32::MIN;
    for k in 0..3 {
        let (p, q) = (t.p[k], t.p[(k + 1) % 3]);
        if (p[1] <= yc && yc < q[1]) || (q[1] <= yc && yc < p[1]) {
            let x = p[0] + (yc - p[1]) * (q[0] - p[0]) / (q[1] - p[1]);
            xl = xl.min(x);
            xr = xr.max(x);
        }
    }
    if xl > xr {
        return [0, 0];
    }
    [ceil_i(xl - 0.5), ceil_i(xr - 0.5)]
}

/// Fast path when a tile contains only one facet: z is guaranteed `Z_EMPTY`, so no z-read/compare.
fn facet_unchecked(b: &mut TilePx<'_>, t: &RTri, spans: &[[i32; 2]]) {
    for (r, &[sa, sb]) in spans.iter().enumerate() {
        let y = b.y0 + r;
        let yc = y as f32 + 0.5;
        let xa = sa.max(b.x0 as i32) as usize;
        let xb = sb.min(b.x1 as i32).max(0) as usize;
        if xa >= xb {
            continue;
        }
        let n = xb - xa;
        let zrow = b.zi(xa, y);
        let prow = (y - b.y0) * b.stride;
        let qy = t.qb * yc + t.qc;
        let xaf = xa as f32;
        let zs = &mut b.z[zrow..zrow + n];
        let ps = &mut b.rows[prow + xa * 4..prow + xb * 4];
        if n <= TILE {
            for (zp, &lx) in zs.iter_mut().zip(&LANE_X) {
                *zp = to_i32_in_range((t.qa * (xaf + lx) + qy).max(0.0).min(f32::from(Z_EMPTY - 1))) as u16;
            }
        } else {
            for (i, zp) in zs.iter_mut().enumerate() {
                *zp = to_i32_in_range((t.qa * ((xa + i) as f32 + 0.5) + qy).max(0.0).min(f32::from(Z_EMPTY - 1))) as u16;
            }
        }
        if let Some(ps) = super::row_px(ps) {
            ps.fill(t.col);
        } else {
            let bytes = t.col.to_le_bytes();
            for p in ps.as_chunks_mut::<4>().0 {
                p.copy_from_slice(&bytes);
            }
        }
    }
}

/// Fill facet `t` into the tile from its row spans (`spans[r]` = row `b.y0 + r`), depth-tested in
/// quantised depth (branch-free lanes).
fn facet(b: &mut TilePx<'_>, t: &RTri, spans: &[[i32; 2]]) {
    for (r, &[sa, sb]) in spans.iter().enumerate() {
        let y = b.y0 + r;
        let yc = y as f32 + 0.5;
        let xa = sa.max(b.x0 as i32) as usize;
        let xb = sb.min(b.x1 as i32).max(0) as usize;
        if xa >= xb {
            continue;
        }
        let n = xb - xa;
        let zrow = b.zi(xa, y);
        let prow = (y - b.y0) * b.stride;
        let qy = t.qb * yc + t.qc;
        let xaf = xa as f32;
        let mut q = [0i32; TILE];
        let lanes = n.min(TILE);
        for (qi, lx) in q[..lanes].iter_mut().zip(&LANE_X) {
            *qi = to_i32_in_range((t.qa * (xaf + lx) + qy).max(0.0).min(f32::from(Z_EMPTY - 1)));
        }
        // Tiles wider than `TILE` (very large screens only): the remaining lanes one by one.
        let depth = |i: usize| {
            if i < TILE {
                q[i]
            } else {
                to_i32_in_range((t.qa * ((xa + i) as f32 + 0.5) + qy).max(0.0).min(f32::from(Z_EMPTY - 1)))
            }
        };
        let zs = &mut b.z[zrow..zrow + n];
        let ps = &mut b.rows[prow + xa * 4..prow + xb * 4];
        if let (Some(ps), true) = (super::row_px(ps), n <= TILE) {
            for ((zp, p), &qi) in zs.iter_mut().zip(ps.iter_mut()).zip(&q) {
                let nearer = qi < i32::from(*zp);
                *zp = if nearer { qi as u16 } else { *zp };
                *p = if nearer { t.col } else { *p };
            }
        } else {
            let bytes = t.col.to_le_bytes();
            for (i, (zp, p)) in zs.iter_mut().zip(ps.as_chunks_mut::<4>().0.iter_mut()).enumerate() {
                let qi = depth(i);
                if qi < i32::from(*zp) {
                    *zp = qi as u16;
                    p.copy_from_slice(&bytes);
                }
            }
        }
    }
}

/// Saturating additive blend of non-negative `[r, g, b]` into a single BGRA pixel slice.
/// Since `p[ch]` is an integer and `a >= 0`, `trunc(min(255, p + a)) == p.saturating_add(trunc(min(255, a)))`.
/// `max(0.0).min(255.0)` on purpose: it maps NaN to 0, where `clamp` would keep NaN.
#[allow(clippy::manual_clamp)]
#[inline(always)]
fn add_px_rgb(p: &mut [u8], ar: f32, ag: f32, ab: f32) {
    p[0] = p[0].saturating_add(to_i32_in_range(ab.max(0.0).min(255.0)) as u8);
    p[1] = p[1].saturating_add(to_i32_in_range(ag.max(0.0).min(255.0)) as u8);
    p[2] = p[2].saturating_add(to_i32_in_range(ar.max(0.0).min(255.0)) as u8);
}

/// Fast core-only line rasteriser (used for all cage rings, strictly back-facing edges, and any
/// crystal edge proven fully occluded in this tile). Uses tile-centre distance reject and skips
/// `sqrt` inside the 100%-coverage core interior.
fn line_core_only(b: &mut TilePx<'_>, l: &RLine, k: &LineK, core_r: f32, vis: TileVis) {
    if vis == TileVis::AllHidden && l.hidden <= 0.0 {
        return;
    }
    let reach = core_r + 0.5;
    let core_r2 = core_r * core_r;
    let solid_r = (core_r - 1.0).max(0.0);
    let solid_r2 = solid_r * solid_r;
    let (minx, maxx) = (l.x0.min(l.x1) - reach, l.x0.max(l.x1) + reach);
    let (miny, maxy) = (l.y0.min(l.y1) - reach, l.y0.max(l.y1) + reach);
    if maxy < b.y0 as f32 || miny >= b.y1 as f32 || maxx < b.x0 as f32 || minx >= b.x1 as f32 {
        return;
    }
    if tile_reject_line(b, l, k, reach) {
        return;
    }
    let t_end = if l.open_end { 1.0 } else { f32::INFINITY };
    let ya = floor_i(miny - 0.5).max(b.y0 as i32) as usize;
    let yb = ceil_i(maxy + 0.5).min(b.y1 as i32).max(0) as usize;
    let c_scale = if vis == TileVis::AllHidden { l.hidden } else { 1.0 };
    let cr = l.core[0] * c_scale;
    let cg = l.core[1] * c_scale;
    let cb = l.core[2] * c_scale;

    for y in ya..yb.max(ya) {
        let yc = y as f32 + 0.5;
        let (mut lo, mut hi) = (minx, maxx);
        if let Some((dx_dy, half)) = k.slope_core {
            let xl = l.x0 + (yc - l.y0) * dx_dy;
            lo = lo.max(xl - half);
            hi = hi.min(xl + half);
        }
        let xa = floor_i(lo - 0.5).max(b.x0 as i32) as usize;
        let xb = ceil_i(hi + 0.5).min(b.x1 as i32).max(0) as usize;
        if xa >= xb {
            continue;
        }
        let ey0 = yc - l.y0;
        let mut exl = xa as f32 + 0.5 - l.x0;
        let mut t_raw = (exl * k.dx + ey0 * k.dy) * k.inv_len2;
        let prow = (y - b.y0) * b.stride;
        if vis != TileVis::Mixed {
            for x in xa..xb {
                if t_raw < t_end {
                    let t = t_raw.clamp(0.0, 1.0);
                    let ex = exl - k.dx * t;
                    let ey = ey0 - k.dy * t;
                    let d2 = ex * ex + ey * ey;
                    if d2 < core_r2 {
                        let off = prow + x * 4;
                        if d2 <= solid_r2 {
                            add_px_rgb(&mut b.rows[off..off + 3], cr, cg, cb);
                        } else {
                            let wc = core_r - d2.sqrt();
                            add_px_rgb(&mut b.rows[off..off + 3], cr * wc, cg * wc, cb * wc);
                        }
                    }
                }
                exl += 1.0;
                t_raw += k.dt_dx;
            }
        } else {
            let zrow = b.zi(xa, y);
            for (i, x) in (xa..xb).enumerate() {
                if t_raw < t_end {
                    let t = t_raw.clamp(0.0, 1.0);
                    let ex = exl - k.dx * t;
                    let ey = ey0 - k.dy * t;
                    let d2 = ex * ex + ey * ey;
                    if d2 < core_r2 {
                        let zq = b.z[zrow + i];
                        let visible = zq == Z_EMPTY || f32::from(zq) >= k.zt0 + k.dzt * t;
                        let cov = if d2 <= solid_r2 { 1.0 } else { core_r - d2.sqrt() };
                        let wc = cov * if visible { 1.0 } else { l.hidden };
                        if wc > 0.0 {
                            let off = prow + x * 4;
                            add_px_rgb(&mut b.rows[off..off + 3], l.core[0] * wc, l.core[1] * wc, l.core[2] * wc);
                        }
                    }
                }
                exl += 1.0;
                t_raw += k.dt_dx;
            }
        }
    }
}

/// Anti-aliased core + soft glow, z-tested against the facets.
fn line(b: &mut TilePx<'_>, l: &RLine, k: &LineK, frame: &Frame, vis: TileVis, avx2: bool) {
    let core_r = frame.hw + 0.5;
    if !l.has_glow || vis == TileVis::AllHidden {
        #[cfg(target_arch = "x86_64")]
        if avx2 {
            // SAFETY: `avx2` verified AVX2 + FMA support at runtime.
            unsafe { line_core_only_avx2(b, l, k, core_r, vis) };
            return;
        }
        line_core_only(b, l, k, core_r, vis);
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if avx2 {
        // SAFETY: `avx2` verified AVX2 + FMA support at runtime.
        unsafe { line_glow_avx2(b, l, k, frame, vis) };
        return;
    }
    let _ = avx2;
    line_scalar_glow(b, l, k, frame, vis);
}

fn line_scalar_glow(b: &mut TilePx<'_>, l: &RLine, k: &LineK, frame: &Frame, vis: TileVis) {
    let core_r = frame.hw + 0.5;
    let reach = l.reach;
    let (minx, maxx) = (l.x0.min(l.x1) - reach, l.x0.max(l.x1) + reach);
    let (miny, maxy) = (l.y0.min(l.y1) - reach, l.y0.max(l.y1) + reach);
    if maxy < b.y0 as f32 || miny >= b.y1 as f32 || maxx < b.x0 as f32 || minx >= b.x1 as f32 {
        return;
    }
    if tile_reject_line(b, l, k, reach) {
        return;
    }
    let inv_glow = 1.0 / frame.glow_r;
    let core_r2 = core_r * core_r;
    let t_end = if l.open_end { 1.0 } else { f32::INFINITY };
    let ya = floor_i(miny - 0.5).max(b.y0 as i32) as usize;
    let yb = ceil_i(maxy + 0.5).min(b.y1 as i32).max(0) as usize;

    for y in ya..yb.max(ya) {
        let yc = y as f32 + 0.5;
        let (mut lo, mut hi) = (minx, maxx);
        if let Some((dx_dy, half)) = k.slope {
            let xl = l.x0 + (yc - l.y0) * dx_dy;
            lo = lo.max(xl - half);
            hi = hi.min(xl + half);
        }
        let xa = floor_i(lo - 0.5).max(b.x0 as i32) as usize;
        let xb = ceil_i(hi + 0.5).min(b.x1 as i32).max(0) as usize;
        if xa >= xb {
            continue;
        }
        let ey0 = yc - l.y0;
        let mut exl = xa as f32 + 0.5 - l.x0;
        let mut t_raw = (exl * k.dx + ey0 * k.dy) * k.inv_len2;
        let prow = (y - b.y0) * b.stride;
        if vis == TileVis::AllVisible {
            for x in xa..xb {
                if t_raw < t_end {
                    let t = t_raw.clamp(0.0, 1.0);
                    let ex = exl - k.dx * t;
                    let ey = ey0 - k.dy * t;
                    let d2 = ex * ex + ey * ey;
                    if d2 < k.reach2 {
                        let d = d2.sqrt();
                        let g = 1.0 - d * inv_glow;
                        let wg = g * g;
                        let off = prow + x * 4;
                        if d < core_r {
                            let wc = (core_r - d).min(1.0);
                            add_px_rgb(
                                &mut b.rows[off..off + 3],
                                l.core[0] * wc + l.glow[0] * wg,
                                l.core[1] * wc + l.glow[1] * wg,
                                l.core[2] * wc + l.glow[2] * wg,
                            );
                        } else {
                            add_px_rgb(&mut b.rows[off..off + 3], l.glow[0] * wg, l.glow[1] * wg, l.glow[2] * wg);
                        }
                    }
                }
                exl += 1.0;
                t_raw += k.dt_dx;
            }
        } else {
            let zrow = b.zi(xa, y);
            for (i, x) in (xa..xb).enumerate() {
                if t_raw < t_end {
                    let t = t_raw.clamp(0.0, 1.0);
                    let ex = exl - k.dx * t;
                    let ey = ey0 - k.dy * t;
                    let d2 = ex * ex + ey * ey;
                    if d2 < k.reach2 {
                        let zq = b.z[zrow + i];
                        let visible = zq == Z_EMPTY || f32::from(zq) >= k.zt0 + k.dzt * t;
                        if visible {
                            let d = d2.sqrt();
                            let g = 1.0 - d * inv_glow;
                            let wg = g * g;
                            let off = prow + x * 4;
                            if d < core_r {
                                let wc = (core_r - d).min(1.0);
                                add_px_rgb(
                                    &mut b.rows[off..off + 3],
                                    l.core[0] * wc + l.glow[0] * wg,
                                    l.core[1] * wc + l.glow[1] * wg,
                                    l.core[2] * wc + l.glow[2] * wg,
                                );
                            } else {
                                add_px_rgb(&mut b.rows[off..off + 3], l.glow[0] * wg, l.glow[1] * wg, l.glow[2] * wg);
                            }
                        } else if d2 < core_r2 {
                            let wc = (core_r - d2.sqrt()).min(1.0) * l.hidden;
                            if wc > 0.0 {
                                let off = prow + x * 4;
                                add_px_rgb(&mut b.rows[off..off + 3], l.core[0] * wc, l.core[1] * wc, l.core[2] * wc);
                            }
                        }
                    }
                }
                exl += 1.0;
                t_raw += k.dt_dx;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Non-degenerate triangles of a keyframe (positions normalised for display).
    fn keyframe_tris(solid: Solid, ico: bool) -> Vec<[V3; 3]> {
        let k = key(solid, ico);
        let mut v = Vec::new();
        let mesh = build_shape(k.shape, k.radius, &mut v);
        assert_eq!(v.len(), mesh.nverts);
        assert!(v.iter().all(|p| p.iter().all(|c| c.is_finite())), "{solid:?}: finite vertices");
        mesh.tris
            .iter()
            .map(|t| t.map(|i| v[i as usize]))
            .filter(|[a, b, c]| len(cross(sub(*b, *a), sub(*c, *a))) > 1e-9)
            .collect()
    }

    /// Distinct face planes `(unit normal, distance)` of the visible surface; every non-degenerate
    /// triangle must lie exactly (1e-9) on one of them.
    fn planes(tris: &[[V3; 3]]) -> Vec<(V3, f64)> {
        let mut out: Vec<(V3, f64)> = Vec::new();
        for [a, b, c] in tris {
            let mut n = normalize(cross(sub(*b, *a), sub(*c, *a)));
            let mut d = dot(n, *a);
            if d < 0.0 {
                n = mul(n, -1.0);
                d = -d;
            }
            assert!((dot(n, *b) - d).abs() < 1e-9 && (dot(n, *c) - d).abs() < 1e-9);
            if !out.iter().any(|(m, e)| dot(*m, n) > 1.0 - 1e-9 && (e - d).abs() < 1e-9) {
                out.push((n, d));
            }
        }
        out
    }

    fn verts_of(tris: &[[V3; 3]]) -> Vec<V3> {
        let mut out: Vec<V3> = Vec::new();
        for t in tris {
            for p in t {
                if !out.iter().any(|q| len(sub(*p, *q)) < 1e-9) {
                    out.push(*p);
                }
            }
        }
        out
    }

    #[test]
    fn meshes_are_closed_two_manifolds() {
        for (name, mesh) in [("octahedral", jit_mesh()), ("icosahedral", ico_mesh())] {
            assert!(mesh.edges.iter().all(|e| e.f1 != u16::MAX), "{name}: every edge has two faces");
            // Euler characteristic of a sphere.
            let chi = mesh.nverts as i64 - mesh.edges.len() as i64 + mesh.tris.len() as i64;
            assert_eq!(chi, 2, "{name}: V - E + F = 2");
        }
        let g = ico_geom();
        assert_eq!((g.w.len(), g.d.len(), g.rhombi.len()), (12, 20, 30));
    }

    #[test]
    fn keyframes_are_the_exact_solids() {
        let g = ico_geom();
        let (diag, axes): (Vec<V3>, Vec<V3>) = (
            OCTANTS.iter().map(|s| normalize(*s)).collect(),
            vec![[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        );
        let on = |n: V3, dirs: &[V3]| dirs.iter().any(|d| dot(n, *d).abs() > 1.0 - 1e-9);
        // (solid, mesh, face planes, visible vertices, plane normals drawn from)
        let cases: [(Solid, bool, usize, usize, &[V3]); 9] = [
            // Flat octant faces keep their (centred) apex vertex: 6 + 8, 12 + 8.
            (Solid::Octahedron, false, 8, 6 + 8, &diag),
            (Solid::StellaOctangula, false, 8, 6 + 8, &diag),
            (Solid::Cuboctahedron, false, 14, 12 + 8, &[]),
            (Solid::Icosahedron, false, 20, 12 + 8, &g.d),
            (Solid::Icosahedron, true, 20, 12 + 20 + 30, &g.d),
            (Solid::SmallStellatedDodecahedron, true, 12, 12 + 20 + 30, &g.w),
            (Solid::GreatDodecahedron, true, 12, 12 + 20 + 30, &g.w),
            (Solid::GreatStellatedDodecahedron, true, 12, 12 + 20 + 30, &g.w),
            (Solid::Dodecahedron, true, 12, 12 + 20 + 30, &g.w),
        ];
        for (solid, ico, nplanes, nverts, dirs) in cases {
            let tris = keyframe_tris(solid, ico);
            let pl = planes(&tris);
            assert_eq!(pl.len(), nplanes, "{solid:?} (ico mesh {ico}): face planes");
            if solid == Solid::Cuboctahedron {
                assert!(pl.iter().all(|(n, _)| on(*n, &diag) || on(*n, &axes)));
            } else {
                assert!(pl.iter().all(|(n, _)| on(*n, dirs)), "{solid:?}: plane normals");
                // Regular solids and Kepler–Poinsot stars: all faces at one distance.
                assert!(pl.iter().all(|(_, d)| (d - pl[0].1).abs() < 1e-9), "{solid:?}: equal plane distances");
            }
            let vs = verts_of(&tris);
            assert_eq!(vs.len(), nverts, "{solid:?} (ico mesh {ico}): mesh vertices in use");
            let k = key(solid, ico);
            let maxr = vs.iter().map(|p| len(*p)).fold(0.0, f64::max);
            assert!((maxr - k.radius).abs() < 1e-9, "{solid:?}: normalised circumradius");
        }

        // Equilateral icosahedron at r = 1/φ; regular octahedron / stella tips.
        let ico: Vec<V3> = verts_of(&keyframe_tris(Solid::Icosahedron, false))
            .into_iter()
            .filter(|p| (len(*p) - 1.0).abs() < 1e-9)
            .collect();
        let dists: Vec<f64> =
            (0..12).flat_map(|i| (i + 1..12).map(move |j| (i, j))).map(|(i, j)| len(sub(ico[i], ico[j]))).collect();
        let e0 = dists.iter().copied().fold(f64::MAX, f64::min);
        assert_eq!(dists.iter().filter(|d| (*d - e0).abs() < 1e-9).count(), 30, "icosahedron: 30 equal edges");
        // Edge / circumradius of the regular icosahedron = 4 / √(10 + 2√5).
        assert!((e0 - 4.0 / (10.0 + 2.0 * 5f64.sqrt()).sqrt()).abs() < 1e-9);
        let stella = verts_of(&keyframe_tris(Solid::StellaOctangula, false));
        let tips = stella.iter().filter(|p| (len(**p) - 1.3).abs() < 1e-9).count();
        assert_eq!(tips, 8, "stella octangula: 8 tetrahedral tips");
        // Great stellated dodecahedron: 20 tips on the dodecahedron directions.
        let gsd = verts_of(&keyframe_tris(Solid::GreatStellatedDodecahedron, true));
        let tips = gsd.iter().filter(|p| (len(**p) - 1.4).abs() < 1e-9).count();
        assert_eq!(tips, 20, "great stellated dodecahedron: 20 tips");
        let ssd = verts_of(&keyframe_tris(Solid::SmallStellatedDodecahedron, true));
        let tips = ssd.iter().filter(|p| (len(**p) - 1.3).abs() < 1e-9).count();
        assert_eq!(tips, 12, "small stellated dodecahedron: 12 tips");
    }

    #[test]
    fn mesh_swap_happens_between_identical_icosahedra() {
        let a: Vec<V3> = verts_of(&keyframe_tris(Solid::Icosahedron, false))
            .into_iter()
            .filter(|p| (len(*p) - 1.0).abs() < 1e-9)
            .collect();
        let b: Vec<V3> = verts_of(&keyframe_tris(Solid::Icosahedron, true))
            .into_iter()
            .filter(|p| (len(*p) - 1.0).abs() < 1e-9)
            .collect();
        assert_eq!(a.len(), 12);
        assert_eq!(b.len(), 12);
        assert!(a.iter().all(|p| b.iter().any(|q| len(sub(*p, *q)) < 1e-9)));
        let pa = planes(&keyframe_tris(Solid::Icosahedron, false));
        let pb = planes(&keyframe_tris(Solid::Icosahedron, true));
        assert!(pa.iter().all(|(n, d)| pb.iter().any(|(m, e)| dot(*n, *m) > 1.0 - 1e-9 && (d - e).abs() < 1e-9)));
    }

    #[test]
    fn timeline_dwells_on_every_solid_and_moves_continuously() {
        for s in Solid::ALL {
            assert_eq!(PolyhedraEngine::solid_at(PolyhedraEngine::phase_of(s)), Some(s), "{}", s.name());
        }
        // Continuity: normalised vertex positions move little between close samples (the mesh
        // swap is compared by surface: both sides are the same icosahedron).
        let mut prev: Option<(usize, Vec<V3>)> = None;
        let n = 4000;
        for i in 0..=n {
            let (shape, r, _) = shape_at(i as f64 / n as f64);
            let mut v = Vec::new();
            let mesh = build_shape(shape, r, &mut v);
            assert!(v.iter().all(|p| p.iter().all(|c| c.is_finite())));
            if let Some((pn, pv)) = &prev {
                if *pn == mesh.nverts {
                    let step = pv.iter().zip(&v).map(|(a, b)| len(sub(*a, *b))).fold(0.0, f64::max);
                    assert!(step < 0.02, "sample {i}: jump {step}");
                }
            }
            prev = Some((mesh.nverts, v));
        }
        // Seamless wrap of live_phase at 1000.
        assert_eq!(shape_at(cycle_pos(0.0)), shape_at(cycle_pos(1000.0)));
    }

    fn bg_at(w: u32, h: u32, x: usize, y: usize) -> u32 {
        let v = View::new(w, h);
        Backdrop::new(w, h, &v, &CYAN_ICE_BACKDROP).px(x, y)
    }

    #[test]
    fn every_solid_renders_shaded_facets_and_glowing_edges() {
        let (w, h) = (640u32, 360u32);
        let mut eng = PolyhedraEngine::new();
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let reg = PolyhedraEngine::region_for(w, h);
        for s in Solid::ALL {
            eng.render_bgra(&mut buf, w, h, PolyhedraEngine::phase_of(s));
            assert!(buf.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
            let mut facet = 0;
            let mut edge = 0;
            for y in reg.y0 as usize..reg.y1 as usize {
                for x in reg.x0 as usize..reg.x1 as usize {
                    let o = (y * w as usize + x) * 4;
                    let px = u32::from_le_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]);
                    if px != bg_at(w, h, x, y) {
                        facet += 1;
                    }
                    if buf[o] > 200 && buf[o + 1] > 170 {
                        edge += 1;
                    }
                }
            }
            assert!(facet > 4000, "{}: {facet} drawn pixels", s.name());
            assert!(edge > 60, "{}: {edge} bright edge pixels", s.name());
            // Outside the region: untouched backdrop.
            assert_eq!(&buf[0..4], &bg_at(w, h, 0, 0).to_le_bytes());
        }
    }

    #[test]
    fn dirty_frames_match_full_frames_pixel_for_pixel() {
        for (w, h) in [(640u32, 360u32), (1280, 720), (333, 517)] {
            let mut inc = PolyhedraEngine::new();
            let mut full = PolyhedraEngine::new();
            // `poisoned` gets every region pixel scrambled before each frame: whatever lies inside
            // the returned rectangles must still come out exact (the desktop composites its icon
            // overlay onto those pixels once, so each must be redrawn from scratch).
            let mut poisoned_eng = PolyhedraEngine::new();
            let mut a = vec![0u8; (w * h * 4) as usize];
            let mut b = a.clone();
            let mut p = a.clone();
            let reg = PolyhedraEngine::region_for(w, h);
            assert_eq!(inc.render_bgra_dirty(&mut a, w, h, 0.0, true), LiveDirty::Full);
            assert_eq!(poisoned_eng.render_bgra_dirty(&mut p, w, h, 0.0, true), LiveDirty::Full);
            // Steps across stella, the mesh swap, the stars and the wrap, then small 144 FPS
            // steps (most tiles stay untouched).
            let mut phase = 0.0f32;
            for step in 0..60 {
                phase = if step < 40 { (phase + 1.0 + step as f32 * 0.37) % 1000.0 } else { phase + 0.45 / 144.0 };
                let d = inc.render_bgra_dirty(&mut a, w, h, phase, true);
                let LiveDirty::Rects(rects) = d else { panic!("incremental frame must be Rects") };
                assert!(rects.len() <= MAX_RECTS, "{} rects", rects.len());
                for (i, r) in rects.iter().enumerate() {
                    assert!(!r.is_empty() && r.x0 >= reg.x0 && r.y0 >= reg.y0 && r.x1 <= reg.x1 && r.y1 <= reg.y1);
                    for o in &rects[i + 1..] {
                        let overlap = r.x0 < o.x1 && o.x0 < r.x1 && r.y0 < o.y1 && o.y0 < r.y1;
                        assert!(!overlap, "{r:?} overlaps {o:?}");
                    }
                }
                full.render_bgra(&mut b, w, h, phase);
                assert!(a == b, "{w}x{h} phase {phase}: incremental frame differs from full");

                for y in reg.y0..reg.y1 {
                    for x in reg.x0..reg.x1 {
                        let o = (y as usize * w as usize + x as usize) * 4;
                        p[o] ^= 0x5A;
                        p[o + 1] = p[o + 1].wrapping_add(77);
                    }
                }
                let d = poisoned_eng.render_bgra_dirty(&mut p, w, h, phase, true);
                assert_eq!(d, LiveDirty::Rects(rects.clone()));
                for r in &rects {
                    for y in r.y0..r.y1 {
                        let o = (y as usize * w as usize + r.x0 as usize) * 4;
                        let e = o + (r.x1 - r.x0) as usize * 4;
                        assert!(p[o..e] == b[o..e], "{w}x{h} phase {phase}: stale pixel inside {r:?}");
                    }
                }
            }
        }
    }

    /// Summed RGB the crystal adds over the backdrop inside the region (its overall tint).
    fn crystal_tint(eng: &mut PolyhedraEngine, w: u32, h: u32, phase: f32) -> [u64; 3] {
        let mut buf = vec![0u8; (w * h * 4) as usize];
        eng.render_bgra(&mut buf, w, h, phase);
        let reg = PolyhedraEngine::region_for(w, h);
        let mut sum = [0u64; 3];
        for y in reg.y0 as usize..reg.y1 as usize {
            for x in reg.x0 as usize..reg.x1 as usize {
                let o = (y * w as usize + x) * 4;
                // Bright pixels only (edges, glints, rims): the shared titanium base cancels out.
                if u32::from(buf[o]) + u32::from(buf[o + 1]) + u32::from(buf[o + 2]) > 220 {
                    for (k, s) in sum.iter_mut().enumerate() {
                        *s += u64::from(buf[o + 2 - k]);
                    }
                }
            }
        }
        sum
    }

    #[test]
    fn default_theme_is_the_original_cyan_ice() {
        assert_eq!(PolyPalette::new(LiveColor::Default, [255, 0, 0], 123.0), CYAN_ICE);
        assert_eq!(PolyBackdrop::new(LiveColor::Default, [255, 0, 0]), CYAN_ICE_BACKDROP);
        assert_eq!(CYAN_ICE.accent, [0.0, 200.0, 255.0]);
        assert_eq!(CYAN_ICE.core_col, [150.0, 232.0, 255.0]);
        // An explicit `Default` renders exactly like a fresh engine.
        let (w, h) = (320u32, 180u32);
        let (mut a, mut b) = (vec![0u8; (w * h * 4) as usize], vec![0u8; (w * h * 4) as usize]);
        PolyhedraEngine::new().render_bgra(&mut a, w, h, 7.0);
        let mut e = PolyhedraEngine::new();
        e.set_color(LiveColor::Crimson, [0; 3]);
        e.render_bgra(&mut b, w, h, 7.0);
        assert!(a != b);
        e.set_color(LiveColor::Default, [0; 3]);
        e.render_bgra(&mut b, w, h, 7.0);
        assert!(a == b, "back to Default restores the signature frame");
    }

    #[test]
    fn themes_tint_the_crystal_distinctly() {
        let (w, h) = (640u32, 360u32);
        let ph = PolyhedraEngine::phase_of(Solid::SmallStellatedDodecahedron);
        let tint = |c: LiveColor, accent: [u8; 3]| {
            let mut e = PolyhedraEngine::new();
            e.set_color(c, accent);
            crystal_tint(&mut e, w, h, ph)
        };
        let [r, g, b] = tint(LiveColor::Default, [0; 3]);
        assert!(b > g && g > r * 2, "default: cyan {r} {g} {b}");
        let [r, g, b] = tint(LiveColor::Crimson, [0; 3]);
        assert!(r > g * 3 / 2 && r > b, "crimson: red-dominant {r} {g} {b}");
        let [r, g, b] = tint(LiveColor::Emerald, [0; 3]);
        assert!(g > r * 2 && g > b, "emerald: green-dominant {r} {g} {b}");
        let [r, g, b] = tint(LiveColor::Borealis, [0; 3]);
        assert!(g > r * 2 && g > b / 2, "borealis: emerald / cyan {r} {g} {b}");
        let [r, g, b] = tint(LiveColor::Violet, [0; 3]);
        assert!(b > g && r > g, "violet {r} {g} {b}");
        let [r, g, b] = tint(LiveColor::Gold, [0; 3]);
        assert!(r > b * 2 && g > b * 3 / 2, "gold {r} {g} {b}");
        // Follow Accent tracks the shell accent: a red accent gives a red crystal.
        let [r, g, b] = tint(LiveColor::Accent, [232, 17, 35]);
        assert!(r > g * 3 / 2 && r > b * 3 / 2, "accent red {r} {g} {b}");
        let [r, g, b] = tint(LiveColor::Accent, [16, 124, 16]);
        assert!(g > r * 3 / 2 && g > b * 3 / 2, "accent green {r} {g} {b}");
    }

    #[test]
    fn hue_shift_turns_over_time_inside_the_dirty_tiles() {
        let (w, h) = (640u32, 360u32);
        let ph = PolyhedraEngine::phase_of(Solid::StellaOctangula);
        let mut e = PolyhedraEngine::new();
        e.set_color(LiveColor::HueShift, [0; 3]);
        // A third of a turn apart (same geometry: the dwell is long), the tint has moved on.
        let step = 120.0 / (360.0 * 12.0 / 1000.0);
        let a = crystal_tint(&mut e, w, h, ph);
        let b = crystal_tint(&mut e, w, h, ph + step * 0.02);
        let c = crystal_tint(&mut e, w, h, ph + step);
        let dom = |s: [u64; 3]| (0..3).max_by_key(|&k| s[k]).unwrap();
        assert_eq!(dom(a), dom(b), "small step: same hue family");
        assert_ne!(dom(a), dom(c), "{a:?} vs {c:?}");
        // The backdrop stays the neutral midnight cache: incremental frames stay exact and every
        // changed pixel lies in the returned rectangles (all inside the fixed region).
        let reg = PolyhedraEngine::region_for(w, h);
        let mut inc = PolyhedraEngine::new();
        let mut full = PolyhedraEngine::new();
        inc.set_color(LiveColor::HueShift, [0; 3]);
        full.set_color(LiveColor::HueShift, [0; 3]);
        let mut cur = vec![0u8; (w * h * 4) as usize];
        let mut want = cur.clone();
        assert_eq!(inc.render_bgra_dirty(&mut cur, w, h, ph, true), LiveDirty::Full);
        for k in 1..12 {
            let phase = ph + k as f32 * 0.4;
            let before = cur.clone();
            let LiveDirty::Rects(rects) = inc.render_bgra_dirty(&mut cur, w, h, phase, true) else {
                panic!("hue_shift frames stay incremental");
            };
            full.render_bgra(&mut want, w, h, phase);
            assert!(cur == want, "phase {phase}: incremental differs from full");
            for y in 0..h as i32 {
                for x in 0..w as i32 {
                    let o = (y * w as i32 + x) as usize * 4;
                    if cur[o..o + 4] != before[o..o + 4] {
                        assert!(rects.iter().any(|r| x >= r.x0 && x < r.x1 && y >= r.y0 && y < r.y1), "({x},{y}) changed outside");
                        assert!(x >= reg.x0 && x < reg.x1 && y >= reg.y0 && y < reg.y1);
                    }
                }
            }
        }
    }

    #[test]
    fn switching_theme_rebuilds_the_backdrop_with_a_full_frame() {
        let (w, h) = (320u32, 180u32);
        let mut e = PolyhedraEngine::new();
        let mut buf = vec![0u8; (w * h * 4) as usize];
        assert_eq!(e.render_bgra_dirty(&mut buf, w, h, 1.0, true), LiveDirty::Full);
        assert!(matches!(e.render_bgra_dirty(&mut buf, w, h, 1.1, true), LiveDirty::Rects(_)));
        e.set_color(LiveColor::Crimson, [0; 3]);
        assert_eq!(e.render_bgra_dirty(&mut buf, w, h, 1.2, true), LiveDirty::Full);
        let corner = PolyBackdrop::new(LiveColor::Crimson, [0; 3]);
        assert!(corner.center[0] > corner.center[2], "warm obsidian");
        // Hue shift over a neutral midnight: switching the hue never touches the cache.
        e.set_color(LiveColor::HueShift, [0; 3]);
        assert_eq!(e.render_bgra_dirty(&mut buf, w, h, 1.3, true), LiveDirty::Full);
        assert!(matches!(e.render_bgra_dirty(&mut buf, w, h, 30.0, true), LiveDirty::Rects(_)));
        assert_eq!(PolyBackdrop::new(LiveColor::HueShift, [0; 3]).center, [10.0, 15.0, 26.0], "#0a0f1a");
    }

    #[test]
    fn small_steps_upload_far_less_than_the_region() {
        let (w, h) = (1920u32, 1080u32);
        let reg = PolyhedraEngine::region_for(w, h);
        let reg_area = i64::from(reg.x1 - reg.x0) * i64::from(reg.y1 - reg.y0);
        let mut eng = PolyhedraEngine::new();
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let mut total = 0i64;
        let n = 40;
        for i in 0..n {
            let ph = i as f32 * (CYCLE as f32 / n as f32);
            eng.render_bgra_dirty(&mut buf, w, h, ph - 0.003, true);
            let LiveDirty::Rects(r) = eng.render_bgra_dirty(&mut buf, w, h, ph, true) else { panic!() };
            total += r.iter().map(|r| i64::from(r.x1 - r.x0) * i64::from(r.y1 - r.y0)).sum::<i64>();
        }
        assert!(total < reg_area * i64::from(n), "average upload {} of region {reg_area}", total / i64::from(n));
    }

    #[test]
    fn region_is_a_quarter_of_4k_or_less_and_right_of_centre() {
        let r = PolyhedraEngine::region_for(3840, 2160);
        let area = i64::from(r.x1 - r.x0) * i64::from(r.y1 - r.y0);
        assert!(area * 4 <= 3840 * 2160, "region {r:?}");
        assert!((r.x0 + r.x1) / 2 > 1920);
        let r = PolyhedraEngine::region_for(10, 6);
        assert!(r.x1 <= 10 && r.y1 <= 6);
        let mut tiny = vec![0u8; 10 * 6 * 4];
        PolyhedraEngine::new().render_bgra(&mut tiny, 10, 6, 3.0);
        assert!(tiny.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
    }

    fn process_cpu_ms() -> f64 {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: plain syscall writing into a local timespec.
        unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
        ts.tv_sec as f64 * 1000.0 + ts.tv_nsec as f64 / 1e6
    }

    /// `cargo test --release -p nfua-desktop-rs polyhedra_bench_4k -- --ignored --nocapture`
    /// 4K incremental frames at 144 FPS steps across the whole morph cycle: wall time, process CPU
    /// time (all threads) and the pixels the desktop would upload to the X server.
    /// `POLYHEDRA_DUMP_DIR=dir` also writes the raw frames (for before / after comparisons).
    #[test]
    #[ignore]
    fn polyhedra_bench_4k() {
        let (w, h) = (3840u32, 2160u32);
        let mut eng = PolyhedraEngine::new();
        let mut buf = vec![0u8; (w * h * 4) as usize];
        eng.render_bgra(&mut buf, w, h, 0.0);
        let dump = std::env::var("POLYHEDRA_DUMP_DIR").ok();
        let step = 0.45f32 / 144.0;
        let n = 400;
        let (mut wall, mut cpu, mut px) = (0.0f64, 0.0f64, 0i64);
        for i in 0..n {
            let ph = i as f32 * (CYCLE as f32 / n as f32);
            eng.render_bgra_dirty(&mut buf, w, h, ph - step, true);
            let (t0, c0) = (std::time::Instant::now(), process_cpu_ms());
            let d = eng.render_bgra_dirty(&mut buf, w, h, ph, true);
            cpu += process_cpu_ms() - c0;
            wall += t0.elapsed().as_secs_f64() * 1000.0;
            px += match d {
                LiveDirty::Rects(r) => super::super::coalesce_present_strips(&r, h, super::super::MAX_PRESENT_STRIPS)
                    .iter()
                    .map(|r| i64::from(r.x1 - r.x0) * i64::from(r.y1 - r.y0))
                    .sum::<i64>(),
                _ => i64::from(w) * i64::from(h),
            };
            if let (Some(dir), true) = (&dump, i % 20 == 0) {
                std::fs::write(format!("{dir}/frame-{i:03}.raw"), &buf).unwrap();
            }
        }
        let nf = f64::from(n);
        eprintln!(
            "polyhedra 4K: wall {:.3} ms/frame, process CPU {:.3} ms/frame, uploaded {:.2} % of the screen",
            wall / nf,
            cpu / nf,
            px as f64 / nf / f64::from(w * h) * 100.0
        );
    }

    /// `POLYHEDRA_PREVIEW_DIR=/tmp cargo test -p nfua-desktop-rs polyhedra_preview -- --ignored`
    /// writes 4K previews of three stars + a timing line.
    #[test]
    #[ignore]
    fn polyhedra_preview() {
        let dir = std::env::var("POLYHEDRA_PREVIEW_DIR").unwrap_or_else(|_| "/tmp".into());
        let (w, h) = (3840u32, 2160u32);
        let mut eng = PolyhedraEngine::new();
        let mut buf = vec![0u8; (w * h * 4) as usize];
        eng.render_bgra(&mut buf, w, h, 0.0);
        let solids =
            [Solid::StellaOctangula, Solid::SmallStellatedDodecahedron, Solid::GreatStellatedDodecahedron];
        for (i, s) in solids.into_iter().enumerate() {
            let ph = PolyhedraEngine::phase_of(s);
            let t0 = std::time::Instant::now();
            let n = 30;
            for k in 0..n {
                eng.render_bgra_dirty(&mut buf, w, h, ph + k as f32 * 0.01, true);
            }
            let ms = t0.elapsed().as_secs_f64() * 1000.0 / f64::from(n);
            eprintln!("{}: {ms:.2} ms / incremental 4K frame", s.name());
            let mut rgba = buf.clone();
            for p in rgba.as_chunks_mut::<4>().0 {
                p.swap(0, 2);
            }
            let path = format!("{dir}/polyhedra-preview-{}.png", i + 1);
            let f = std::fs::File::create(&path).unwrap();
            let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w, h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&rgba).unwrap();
        }
        // Every keyframe + a few mid-morph frames at 720p.
        let (w, h) = (1280u32, 720u32);
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let mut phases: Vec<f32> = Solid::ALL.iter().map(|s| PolyhedraEngine::phase_of(*s)).collect();
        phases.extend([3.0, 9.5, 20.0, 27.0, 37.5]);
        for (i, ph) in phases.into_iter().enumerate() {
            eng.render_bgra(&mut buf, w, h, ph);
            for p in buf.as_chunks_mut::<4>().0 {
                p.swap(0, 2);
            }
            let f = std::fs::File::create(format!("{dir}/polyhedra-frame-{i:02}.png")).unwrap();
            let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w, h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&buf).unwrap();
        }
    }
}
