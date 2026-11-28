//! Recipe 1 must never change: an existing session keeps its avatar.
//! `tests/golden/v1.txt` holds the shapes of every silhouette with seeds
//! that reach every eye and mark style. After a deliberate change to an
//! unreleased recipe, regenerate it with `UPDATE_GOLDEN=1 cargo test`.

use std::fmt::Write as _;

use clast_browser_avatar::{GRID, Ink, LATEST, SILHOUETTES, Shape, avatar};

const SEEDS: [&str; 4] = [
    "f09a1c2dbd7dbb267686613b898c94a8",
    "8f0be21124179c3dd9f73817ce6e118d",
    "e8180a6bd4f43a2afffcd3c12ef89057",
    "eff26b5010af3177d161e79587a766ec",
];

fn line(shape: &Shape) -> String {
    let ink = match shape.ink {
        Ink::Session => "session",
        Ink::Body => "body",
        Ink::Eye => "eye",
    };
    format!(
        "{} {} {} {} r{} {ink}",
        shape.x, shape.y, shape.w, shape.h, shape.radius
    )
}

fn render() -> String {
    let mut out = String::new();
    for silhouette in 0..SILHOUETTES {
        for seed in SEEDS {
            writeln!(out, "# silhouette {silhouette} seed {seed}").unwrap();
            for shape in avatar(seed, silhouette, 1).unwrap() {
                writeln!(out, "{}", line(&shape)).unwrap();
            }
        }
    }
    out
}

#[test]
fn recipe_1_matches_its_golden_file() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/v1.txt");
    let got = render();
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(path, &got).unwrap();
    }
    let want = std::fs::read_to_string(path).unwrap();
    assert!(got == want, "recipe 1 changed; see {path}");
}

#[test]
fn the_same_inputs_give_the_same_shapes() {
    for silhouette in 0..SILHOUETTES {
        assert_eq!(
            avatar(SEEDS[1], silhouette, LATEST),
            avatar(SEEDS[1], silhouette, LATEST)
        );
    }
}

#[test]
fn every_shape_lies_in_the_grid_and_the_background_comes_first() {
    for silhouette in 0..SILHOUETTES {
        for seed in SEEDS {
            let shapes = avatar(seed, silhouette, 1).unwrap();
            assert_eq!(shapes[0].ink, Ink::Session);
            assert_eq!((shapes[0].w, shapes[0].h), (GRID, GRID));
            for s in &shapes {
                assert!(s.x + s.w <= GRID && s.y + s.h <= GRID, "{s:?}");
                assert!(s.radius * 2 <= s.w.min(s.h) || s.radius == 0, "{s:?}");
            }
        }
    }
}

#[test]
fn the_seeds_reach_every_eye_and_mark_style() {
    let styles: std::collections::HashSet<_> = SEEDS
        .iter()
        .map(|seed| {
            let shapes = avatar(seed, 0, 1).unwrap();
            let eye = shapes.iter().find(|s| s.ink == Ink::Eye).unwrap();
            (eye.w, eye.h, shapes.len())
        })
        .collect();
    assert_eq!(styles.len(), SEEDS.len(), "{styles:?}");
}

#[test]
fn the_eyes_and_the_mark_share_one_axis() {
    // Twice the axis: the left edge of the first shape plus the right edge
    // of the last.
    let axis = |shapes: &[&Shape]| {
        let (first, last) = (shapes[0], shapes[shapes.len() - 1]);
        first.x + last.x + last.w
    };
    for silhouette in 0..SILHOUETTES {
        for seed in SEEDS {
            let shapes = avatar(seed, silhouette, 1).unwrap();
            let eyes: Vec<_> = shapes.iter().filter(|s| s.ink == Ink::Eye).collect();
            let mark: Vec<_> = shapes[1..]
                .iter()
                .filter(|s| s.ink == Ink::Session)
                .collect();
            assert_eq!(axis(&eyes), axis(&mark), "{silhouette} {seed}");
        }
    }
}

#[test]
fn silhouettes_differ() {
    let figures: std::collections::HashSet<_> = (0..SILHOUETTES)
        .map(|s| {
            avatar(SEEDS[0], s, 1)
                .unwrap()
                .into_iter()
                .filter(|shape| shape.ink == Ink::Body)
                .map(|shape| line(&shape))
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(figures.len(), usize::from(SILHOUETTES));
}

#[test]
fn an_unknown_recipe_or_silhouette_draws_nothing() {
    assert_eq!(avatar(SEEDS[0], 0, 0), None);
    assert_eq!(avatar(SEEDS[0], 0, LATEST + 1), None);
    assert_eq!(avatar(SEEDS[0], SILHOUETTES, 1), None);
}
