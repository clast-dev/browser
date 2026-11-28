//! A session's avatar: the service assigns a seed, a silhouette and a
//! recipe version (`SessionIdentity`), and [`avatar`] turns them into
//! rounded rectangles on a [`GRID`]-unit square. A painter scales them to
//! its size and picks each [`Ink`]'s color; [`Ink::Session`] is always the
//! session's own color, so the avatar matches the session's chip.
//!
//! A recipe never changes once released: an existing session keeps the
//! recipe stored with it, so a new look is a new recipe beside the old one.

/// The side of the square every [`Shape`] lies in.
pub const GRID: u8 = 32;

/// The newest recipe [`avatar`] draws.
pub const LATEST: u32 = 1;

/// How many silhouettes recipe 1 has.
pub const SILHOUETTES: u8 = 12;

/// Which color a painter fills a [`Shape`] with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ink {
    /// The session's color.
    Session,
    /// The figure: dark on every session color.
    Body,
    /// The eyes: light on [`Ink::Body`].
    Eye,
}

/// A rectangle with rounded corners, in grid units. Paint shapes in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shape {
    pub x: u8,
    pub y: u8,
    pub w: u8,
    pub h: u8,
    pub radius: u8,
    pub ink: Ink,
}

/// The shapes of `seed`'s avatar with silhouette `silhouette` in `recipe`,
/// background first. `None` for a recipe this crate does not know or a
/// silhouette the recipe does not have.
pub fn avatar(seed: &str, silhouette: u8, recipe: u32) -> Option<Vec<Shape>> {
    match recipe {
        1 => v1(seed, silhouette),
        _ => None,
    }
}

/// Where a silhouette's face goes: the eyes' row, their distance from the
/// middle and the mark's row.
struct Face {
    cx: u8,
    eyes: u8,
    dx: u8,
    mark: u8,
}

const fn body(x: u8, y: u8, w: u8, h: u8, radius: u8) -> Shape {
    Shape {
        x,
        y,
        w,
        h,
        radius,
        ink: Ink::Body,
    }
}

fn v1(seed: &str, silhouette: u8) -> Option<Vec<Shape>> {
    let (figure, face): (&[Shape], Face) = match silhouette {
        // Blob.
        0 => (
            &[body(6, 7, 20, 20, 10)],
            Face {
                cx: 16,
                eyes: 14,
                dx: 4,
                mark: 20,
            },
        ),
        // Bot with an antenna.
        1 => (
            &[
                body(15, 4, 2, 6, 1),
                body(14, 2, 4, 4, 2),
                body(7, 9, 18, 16, 3),
            ],
            Face {
                cx: 16,
                eyes: 15,
                dx: 4,
                mark: 20,
            },
        ),
        // Ghost.
        2 => (
            &[
                body(8, 6, 16, 18, 8),
                body(8, 15, 16, 9, 0),
                body(8, 21, 6, 6, 3),
                body(13, 21, 6, 6, 3),
                body(18, 21, 6, 6, 3),
            ],
            Face {
                cx: 16,
                eyes: 13,
                dx: 4,
                mark: 19,
            },
        ),
        // Bear.
        3 => (
            &[
                body(7, 5, 7, 7, 3),
                body(18, 5, 7, 7, 3),
                body(7, 8, 18, 18, 9),
            ],
            Face {
                cx: 16,
                eyes: 15,
                dx: 4,
                mark: 21,
            },
        ),
        // Bunny.
        4 => (
            &[
                body(10, 2, 4, 11, 2),
                body(18, 2, 4, 11, 2),
                body(7, 10, 18, 17, 8),
            ],
            Face {
                cx: 16,
                eyes: 17,
                dx: 4,
                mark: 22,
            },
        ),
        // Frog: the eyes sit in the bumps.
        5 => (
            &[
                body(5, 11, 22, 15, 7),
                body(6, 7, 8, 8, 4),
                body(18, 7, 8, 8, 4),
            ],
            Face {
                cx: 16,
                eyes: 11,
                dx: 6,
                mark: 20,
            },
        ),
        // Owl with tufts.
        6 => (
            &[
                body(8, 5, 5, 5, 1),
                body(19, 5, 5, 5, 1),
                body(8, 8, 16, 19, 6),
            ],
            Face {
                cx: 16,
                eyes: 14,
                dx: 4,
                mark: 21,
            },
        ),
        // Slime with a drop on top.
        7 => (
            &[body(13, 9, 6, 6, 3), body(5, 13, 22, 14, 7)],
            Face {
                cx: 16,
                eyes: 18,
                dx: 5,
                mark: 23,
            },
        ),
        // Mushroom: the face is on the stem.
        8 => (
            &[body(10, 15, 12, 12, 3), body(4, 5, 24, 12, 6)],
            Face {
                cx: 16,
                eyes: 20,
                dx: 3,
                mark: 24,
            },
        ),
        // Alien with two antennae.
        9 => (
            &[
                body(10, 4, 2, 7, 1),
                body(20, 4, 2, 7, 1),
                body(9, 2, 4, 4, 2),
                body(19, 2, 4, 4, 2),
                body(8, 10, 16, 16, 8),
            ],
            Face {
                cx: 16,
                eyes: 16,
                dx: 4,
                mark: 21,
            },
        ),
        // Robot with bolts.
        10 => (
            &[
                body(5, 13, 3, 6, 1),
                body(24, 13, 3, 6, 1),
                body(8, 8, 16, 16, 2),
            ],
            Face {
                cx: 16,
                eyes: 14,
                dx: 4,
                mark: 20,
            },
        ),
        // Bird with a beak and a tuft.
        11 => (
            &[
                body(14, 4, 4, 6, 2),
                body(23, 15, 5, 3, 1),
                body(6, 8, 18, 18, 9),
            ],
            Face {
                cx: 15,
                eyes: 14,
                dx: 4,
                mark: 20,
            },
        ),
        _ => return None,
    };
    let hash = fnv1a(seed.as_bytes());
    let mut shapes = vec![Shape {
        x: 0,
        y: 0,
        w: GRID,
        h: GRID,
        radius: 6,
        ink: Ink::Session,
    }];
    shapes.extend_from_slice(figure);
    // FNV-1a's low bits barely vary across hex seeds; its high bits do.
    shapes.extend(eyes(&face, ((hash >> 32) % 4) as u8));
    shapes.extend(mark(&face, ((hash >> 40) % 4) as u8));
    Some(shapes)
}

/// Two eyes in one of four styles.
fn eyes(face: &Face, style: u8) -> [Shape; 2] {
    // Width, height and radius of one eye.
    let (w, h, radius) = match style {
        0 => (3, 3, 1),
        1 => (4, 4, 2),
        2 => (4, 2, 1),
        _ => (2, 4, 1),
    };
    let at = |x: u8| Shape {
        x,
        y: face.eyes - h / 2,
        w,
        h,
        radius,
        ink: Ink::Eye,
    };
    // The right eye mirrors the left about `cx`, also for odd widths.
    let left = face.cx - face.dx - w / 2;
    [at(left), at(2 * face.cx - w - left)]
}

/// A small mark under the eyes in the session's color.
fn mark(face: &Face, style: u8) -> Vec<Shape> {
    let ink = |x, y, w, h| Shape {
        x,
        y,
        w,
        h,
        radius: 1,
        ink: Ink::Session,
    };
    let (cx, y) = (face.cx, face.mark);
    match style {
        // A mouth.
        0 => vec![ink(cx - 3, y, 6, 2)],
        // Cheeks.
        1 => vec![
            ink(cx - face.dx - 1, y - 1, 2, 2),
            ink(cx + face.dx - 1, y - 1, 2, 2),
        ],
        // A dot.
        2 => vec![ink(cx - 2, y - 1, 4, 3)],
        // Fangs.
        _ => vec![ink(cx - 3, y, 2, 3), ink(cx + 1, y, 2, 3)],
    }
}

/// 64-bit FNV-1a: stable across platforms and releases.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &b| {
        (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a_matches_the_reference_vectors() {
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
    }
}
