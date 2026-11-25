// The agent cursor: one drop of clear, slightly blue glass (the "merge5"
// design), drawn over a transparent surface that sits above the page.
// Settings arrive in `P` (settings.rs).
//
// Light model (one height field, no second contour):
//   - the middle looks straight through to the page; the bending and a light
//     frost live in a band at the rim (REFR_BAND);
//   - the body absorbs like tinted glass seen at a grazing angle: clear in
//     the middle, denser toward the rim (one smooth gradient, no line), and
//     scatters a little toward the rim over dark pages;
//   - a droplet gradient across the whole body: the flank facing the light is
//     denser, the far side (the notch) is clearer and glows (caustic);
//   - one feathered light lies along the lit shoulder, none pooled at the tip;
//   - over a saturated page the whole body lifts toward a pale glass;
//   - over a light page the middle clears and text under it is veiled toward
//     the page tone; over a mid-grey or dark page the body lifts evenly;
//   - the click swells the actual body first, then releases a soft wave.
//
// The page itself is not drawn here: it shows through the surface. `glass`
// computes the pixel the eye should see over a page pixel `base`, and `over`
// turns that into a premultiplied colour and alpha that give exactly that
// pixel where the page still is what the backdrop snapshot says, and let
// the live page through otherwise. Where the glass bends or frosts the
// page, it adds the difference between the bent and the straight backdrop
// sample to what shows through.
//
// Units: "u" = cursor units, the 26x26 box of the design's path. Positions
// are in device px of the surface, y down, and refer to the hotspot (the
// visible tip).

struct Frame {
    view: vec4f,     // surface w, h (px), time (s), backdrop mix (0 lighting only .. 1 refracting)
    hot: vec4f,      // hotspot x, y (px), px per unit, how far from the centroid anything is drawn (u)
    anim: vec4f,     // press dip (0..), click time (s, <0 none), idle (0..1), -
    backdrop: vec4f, // the backdrop snapshot's rect: x, y, w, h (px)
    stats: vec4f,    // the backdrop under the cursor: lightness, saturation, -, -
    mean: vec4f,     // its mean colour (linear)
    outline: vec4f,  // the target element's box: x, y, w, h (px)
    outline_k: vec4f // its opacity, px per point, -, -
};

struct Params {
    p: array<vec4f, 10>,
};

@group(0) @binding(0) var<uniform> f: Frame;
@group(0) @binding(1) var<uniform> P: Params;
@group(0) @binding(2) var sdf_tex: texture_2d<f32>;
@group(0) @binding(3) var backdrop_tex: texture_2d<f32>;
@group(0) @binding(4) var samp: sampler;

// Named settings (order must match Settings::pack).
fn refraction() -> f32 { return P.p[0].x; }   // inward shift at the rim (u)
fn bevel() -> f32 { return P.p[0].y; }        // width of the curved profile (u)
fn frost() -> f32 { return P.p[0].z; }        // backdrop blur radius (u)
fn density() -> f32 { return P.p[0].w; }      // absorption (colour over light pages)
fn haze() -> f32 { return P.p[1].x; }         // scatter (presence over dark pages)
fn colour() -> f32 { return P.p[1].y; }       // 0 neutral smoke .. 1 full tint
fn edge_k() -> f32 { return P.p[1].z; }       // extra density in the last unit before the rim
fn saturation() -> f32 { return P.p[1].w; }
fn tint_srgb() -> vec3f { return P.p[2].xyz; }
fn light_angle() -> f32 { return P.p[2].w; }  // radians, screen space (y down)
fn specular() -> f32 { return P.p[3].x; }     // rim highlight
fn spec_width() -> f32 { return P.p[3].y; }   // u
fn shade() -> f32 { return P.p[3].z; }        // density on the lit flank
fn caustic() -> f32 { return P.p[3].w; }      // glow on the far side
fn opacity() -> f32 { return P.p[4].x; }
fn shadow_k() -> f32 { return P.p[4].y; }
fn shadow_blur() -> f32 { return P.p[4].z; }  // u
fn shadow_off() -> f32 { return P.p[4].w; }   // u, away from the light
fn adapt() -> f32 { return P.p[5].x; }        // 0 fixed look .. 1 follows backdrop brightness
fn idle_amt() -> f32 { return P.p[5].y; }
fn idle_speed() -> f32 { return P.p[5].z; }
fn ripple_size() -> f32 { return P.p[5].w; }   // u, how far the ring travels past the body
fn ripple_time() -> f32 { return P.p[6].x; }   // s
fn ripple_width() -> f32 { return P.p[6].y; }  // u
fn ripple_k() -> f32 { return P.p[6].z; }      // ring strength
fn ripple_center() -> f32 { return P.p[6].w; } // 0 body centre .. 1 tip
fn press_dip() -> f32 { return P.p[7].x; }
fn rim_k() -> f32 { return P.p[7].y; }         // extra absorption and scatter toward the rim
fn glint_k() -> f32 { return P.p[7].z; }       // soft light along the lit shoulder
fn lift_k() -> f32 { return P.p[7].w; }        // body lift over a saturated page
fn drift() -> f32 { return P.p[8].x; }         // u, idle sway of what the glass shows
fn ripple_bend() -> f32 { return P.p[8].y; }   // how much the ring bends the page (0 = none)
fn clear_k() -> f32 { return P.p[8].z; }       // how much the middle clears over a light page
fn veil_k() -> f32 { return P.p[8].w; }        // lifts dark glyphs under the glass toward the page tone
fn dark_lift() -> f32 { return P.p[9].x; }     // body lift over a mid-grey or dark page
fn ripple_hug() -> f32 { return P.p[9].y; }    // film joining the young wave to the edge

@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let p = vec2f(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4f(p * 2.0 - 1.0, 0.0, 1.0);
}

// ---------------------------------------------------------------- shape SDF

const HOT = vec2f(2.6625, 2.8625);      // tip: the path's extreme point toward top-left
const CENTROID = vec2f(11.418, 11.450); // area centroid of the path

// Exact and softened signed distance to the design's path and its local
// half-width, baked on the CPU (shape.rs) into a float texture. Must match
// shape::{ORIGIN, SPAN, N}.
const SDF_ORIGIN = -10.0;
const SDF_SPAN = 46.0;
const SDF_N = 512;

fn sdf_texel(i: vec2i) -> vec3f {
    return textureLoad(sdf_tex, i, 0).rgb;
}

// Bilinear lookup of (exact, soft, local half-width); outside the baked square, the distance to
// the square's edge is added (an upper bound only used in the far field).
fn sd_pair(q: vec2f) -> vec3f {
    let n = f32(SDF_N);
    let t = (q - SDF_ORIGIN) / SDF_SPAN * n - 0.5;
    let tc = clamp(t, vec2f(0.0), vec2f(n - 1.0));
    let i0 = vec2i(floor(tc));
    let i1 = min(i0 + 1, vec2i(SDF_N - 1));
    let fr = tc - floor(tc);
    let top = mix(sdf_texel(i0), sdf_texel(vec2i(i1.x, i0.y)), fr.x);
    let bot = mix(sdf_texel(vec2i(i0.x, i1.y)), sdf_texel(i1), fr.x);
    let v = mix(top, bot, fr.y);
    return vec3f(v.xy + length(t - tc) * SDF_SPAN / n, v.z);
}

fn ease_out(x: f32) -> f32 {
    let t = clamp(x, 0.0, 1.0);
    return 1.0 - pow(1.0 - t, 3.0);
}

// ---------------------------------------------------------------- click ring

// A Gaussian band fades in while the swollen rim relaxes. Its distance field
// becomes entirely radial by 35% of the click duration.
// `dx`: exact distance to the body. Returns (alpha, signed position across
// the band in -1..1, blend toward the circle).
const RING_R0 = 12.6; // u, the circle the contour settles into (the body fits in it); renderer.rs has it too
fn ring_band(q: vec2f, dx: f32, click: f32, ppu: f32) -> vec3f {
    let dur = ripple_time();
    if (click < 0.0 || click > dur) {
        return vec3f(0.0);
    }
    let u = click / dur;
    let c = mix(CENTROID, HOT, ripple_center());
    let m = smoothstep(0.18, 0.35, u);
    let radius = RING_R0 + ripple_size() * ease_out(u);
    let x = mix(dx, length(q - c) - radius, m);
    let w = max(ripple_width(), 1.0 / ppu);
    let band = exp(-2.7726 * x * x / (w * w));
    let env = smoothstep(0.20, 0.35, u) * (1.0 - smoothstep(0.35, 1.0, u));
    return vec3f(band * env * ripple_k(), clamp(x / w, -1.0, 1.0), m);
}

// ---------------------------------------------------------------- profile

// Refraction profile from the rim (t = 0) to the dome's top (t = 1): squircle
// height, its normal, Snell at n = 1.5, normalised so the rim gives 1.
const TAN_DMAX = 1.1180; // tan(90° - asin(1/1.5))
fn squircle_slope(t: f32) -> f32 {
    let a = 1.0 - t;
    return a * a * a * pow(max(1.0 - a * a * a * a, 1e-5), -0.75);
}
fn profile(t: f32) -> f32 {
    let th = atan(squircle_slope(t));
    let dv = th - asin(sin(th) / 1.5);
    return tan(dv) / TAN_DMAX;
}

// ---------------------------------------------------------------- sampling

// The backdrop snapshot at a surface position, clamped to the snapshot.
fn page_at(p: vec2f) -> vec3f {
    let lo = f.backdrop.xy + 0.5;
    let hi = f.backdrop.xy + f.backdrop.zw - 0.5;
    let uv = (clamp(p, lo, hi) - f.backdrop.xy) / f.backdrop.zw;
    return textureSampleLevel(backdrop_tex, samp, uv, 0.0).rgb;
}

// Disc blur of the backdrop: the frost is a unit or less wide.
const FROST_TAPS = 16;
fn frosted_at(p: vec2f, radius_px: f32) -> vec3f {
    var acc = vec3f(0.0);
    var wsum = 0.0;
    for (var i = 0; i < FROST_TAPS; i++) {
        let fi = f32(i);
        let r = sqrt((fi + 0.5) / f32(FROST_TAPS)) * radius_px;
        let a = fi * 2.39996;
        let w = 1.0 - 0.7 * (fi / f32(FROST_TAPS));
        acc += page_at(p + vec2f(cos(a), sin(a)) * r) * w;
        wsum += w;
    }
    return acc / wsum;
}

fn luma(c: vec3f) -> f32 {
    return dot(c, vec3f(0.2126, 0.7152, 0.0722));
}

fn srgb_to_linear(c: vec3f) -> vec3f {
    return select(pow((c + 0.055) / 1.055, vec3f(2.4)), c / 12.92, c <= vec3f(0.04045));
}
fn linear_to_srgb(c: vec3f) -> vec3f {
    return select(1.055 * pow(c, vec3f(1.0 / 2.4)) - 0.055, c * 12.92, c <= vec3f(0.0031308));
}

fn shadow_fall(d: f32, blur: f32) -> f32 {
    let x = clamp((d + 0.5 * blur) / (2.2 * blur), 0.0, 1.0);
    return (1.0 - x) * (1.0 - x);
}

// ---------------------------------------------------------------- glass

// Width of the band at the rim where the glass bends the page (u). Inside
// it the body looks straight through.
const REFR_BAND = 3.5;
// Over a saturated page the body absorbs at least as if the page were this light,
// so white lettering under it dims while the page colour lifts (lift_k).
const CHROMA_BIAS = 0.6;
// Idle period (s) at idle speed 1.
const IDLE_PERIOD = 4.0;
// The lit shoulder: the upper edge, from the tip toward the wing.
const SHOULDER_DIR = vec2f(0.941, 0.338);
const SHOULDER_IN = vec2f(-0.338, 0.941);

// The pixel at `p` as the eye should see it over a page pixel `base`.
// `seen` is the page pixel the backdrop reports there (the assumed page
// without one): judgements about the page use it, so `glass` stays affine
// in `base`. With `sampled`, backdrop pixels are available.
fn glass(p: vec2f, base: vec3f, seen: vec3f, sampled: bool) -> vec3f {
    let cur = f.hot.xy;
    let press = f.anim.x;
    // Anchor the breath at the hotspot so idle never moves the indicated point.
    let phase = f.view.z * idle_speed() * 6.2831853 / IDLE_PERIOD;
    let ppu = f.hot.z * (1.0 - press) * (1.0 + 0.015 * f.anim.z * idle_amt() * sin(phase));
    let q = HOT + (p - cur) / ppu;
    if (length(q - CENTROID) > f.hot.w) {
        return base;
    }
    let click = f.anim.y;
    let idle = f.anim.z * idle_amt();
    let tt = f.view.z * idle_speed();
    let op = opacity();
    let press_f = clamp(press / max(press_dip(), 1e-4), 0.0, 1.0);

    // How light the page under the cursor is (-1 dark .. +1 light) and how
    // saturated (0 .. 1). Without backdrop pixels both stay 0 (the fixed look).
    var bias = 0.0;
    var chroma = 0.0;
    var dim = 0.0;
    var page_mean = vec3f(0.5);
    if (sampled) {
        bias = (smoothstep(0.30, 0.86, f.stats.x) * 2.0 - 1.0) * adapt();
        chroma = smoothstep(0.30, 0.58, f.stats.y) * adapt();
        // Mid-grey and darker pages: the body would match the page, so it lifts.
        dim = (1.0 - smoothstep(0.56, 0.76, f.stats.x)) * adapt();
        page_mean = f.mean.rgb;
    }
    let lightp0 = max(bias, 0.0);
    // Tinted glass shows its colour over light pages and its scatter and
    // highlights over dark ones; lean each term toward where it can be seen.
    // Over a saturated page added light turns into a pale sticker, so there
    // the glass separates by absorbing and by its darker edge instead.
    // Without backdrop pixels the page may be white, so the fixed look keeps
    // more body than the adaptive one does at mid brightness.
    let blind = select(1.5, 1.0, sampled);
    let dens_k = density() * (1.0 + 0.55 * mix(bias, max(bias, CHROMA_BIAS), chroma)) * blind;
    let haze_k = haze() * (1.0 - 0.75 * bias) * (1.0 - 0.50 * chroma);
    let glow_k = caustic() * (1.0 - 0.60 * chroma) * (1.0 - 0.5 * max(bias, 0.0));
    let spec_k = specular() * (1.0 - 0.45 * max(bias, 0.0)) * (1.0 + 0.40 * chroma);
    // On light paper the contact shadow adds local silhouette contrast.
    let shadow_s = shadow_k() * (1.0 + 0.5 * bias) * (1.0 - 0.09 * lightp0);

    // Idle: one slow cycle. The light direction swings, the shoulder light
    // slides, and what the glass shows sways a fraction of a unit. Nothing
    // travels across the body.
    let ph = tt * 6.2831853 / IDLE_PERIOD;
    let ang = light_angle() + idle * 0.42 * sin(ph);
    let L2 = vec2f(cos(ang), sin(ang));
    let breathe = 1.0 + idle * 0.30 * sin(ph + 1.3);
    let sway = idle * drift() * vec2f(cos(ph), sin(ph));

    // Shadow, cast away from the light: a tight contact layer and a wider soft one.
    let sdir = -vec2f(cos(light_angle()), sin(light_angle()));
    let blur = max(shadow_blur() * (1.0 + 0.25 * lightp0), 0.05);
    let d1 = sd_pair(q - sdir * shadow_off() * mix(0.7, 1.0, lightp0)).x;
    let d2 = sd_pair(q - sdir * shadow_off() * 1.4).x;
    let shadow_a = (shadow_fall(d1, blur * 0.45) * 0.62 + shadow_fall(d2, blur * 1.7) * 0.38) * shadow_s;
    // A glass shadow carries a little of the glass's colour.
    let shadow_c = vec3f(1.0) - 0.30 * srgb_to_linear(tint_srgb());
    let shade_f = vec3f(1.0) - shadow_c * clamp(shadow_a, 0.0, 1.0) * op;
    var bg = base * shade_f;

    let tint = srgb_to_linear(tint_srgb());
    let smoke = mix(vec3f(luma(tint)), tint, colour());
    let milk = srgb_to_linear(mix(vec3f(1.0), tint_srgb(), 0.30));

    // Move the actual optical surface before release. Coverage, absorption and
    // the bevel all follow this surface, so only one rim exists during contact.
    let u = click / ripple_time();
    let swell = 2.2 * ripple_hug() * smoothstep(0.0, 0.17, u) * (1.0 - smoothstep(0.18, 0.35, u));
    let ds = sd_pair(q) - vec3f(swell, swell, -swell);
    let d = ds.x;

    // Exact outward normal (sharp silhouette lighting, and the ring's direction).
    let ex = 0.05;
    let nx = sd_pair(q + vec2f(ex, 0.0)).x - sd_pair(q - vec2f(ex, 0.0)).x;
    let ny = sd_pair(q + vec2f(0.0, ex)).x - sd_pair(q - vec2f(0.0, ex)).x;
    let n_out = normalize(vec2f(nx, ny) + vec2f(1e-6, 0.0));

    // Click ring, under the body: a thin ridge of the same glass. It bends
    // the page a little, tints it over light pages and catches light over
    // dark ones.
    let rb3 = ring_band(q, d, click, ppu);
    let ra = rb3.x * op;
    if (ra > 0.001) {
        // Judged per pixel, so one ring is dark on the paper and light on the photo.
        let light01 = smoothstep(0.55, 0.85, linear_to_srgb(vec3f(luma(seen * shade_f))).x);
        var under = bg;
        if (sampled) {
            let c = mix(CENTROID, HOT, ripple_center());
            let rn = normalize(mix(n_out, normalize(q - c + vec2f(1e-5, 0.0)), rb3.z));
            let at = p - rn * rb3.y * ripple_bend() * ripple_width() * ppu;
            under = bg + (page_at(at) - page_at(p)) * shade_f * min(1.0, 2.0 * ra);
        }
        // pow(0, 0) is undefined in WGSL: a black tint with no path must
        // still transmit, so the base never reaches zero.
        let film = under * pow(max(smoke, vec3f(1e-4)), vec3f(ra * 2.2 * mix(0.10, 1.0, light01)));
        bg = mix(film, milk, ra * mix(0.68, 0.06, light01) * (1.0 + 0.6 * chroma));
    }

    let cover = smoothstep(-0.5, 0.5, -d * ppu);
    if (cover <= 0.0) {
        return bg;
    }

    // Normal of the softened field, NOT normalised: opposite sides of the thin
    // arrow cancel smoothly along its spine, so no ridge shows there.
    let e = 0.25;
    let gx = sd_pair(q + vec2f(e, 0.0)).y - sd_pair(q - vec2f(e, 0.0)).y;
    let gy = sd_pair(q + vec2f(0.0, e)).y - sd_pair(q - vec2f(0.0, e)).y;
    let grad = vec2f(gx, gy) / (2.0 * e);
    let gl = length(grad);
    let dirn = grad / max(gl, 1e-4);

    let depth = max(-d, 0.0);

    // Dome: t runs 0 at the rim to 1 on the spine, across the full local width.
    let hw = max(ds.z, 0.05);
    let bev = max(min(bevel(), hw), 0.05);
    let t = clamp(-ds.y / bev, 0.0, 1.0);
    // Rim weight: 1 at the silhouette, 0 with zero slope on the spine, so the
    // gradient has no crease where the two flanks meet.
    let rimw = pow(1.0 - t, 2.6);
    // Droplet gradient weights, alive across the whole body, not only the rim.
    let fall = pow(1.0 - t, 1.15) * min(gl, 1.0);
    let lit = max(dot(dirn, L2), 0.0) * fall;
    let far = max(dot(dirn, -L2), 0.0) * fall;

    // What the glass transmits. The bending lives in the rim band and is
    // steepest in its outer third; the middle looks straight through.
    var rgb = base;
    if (sampled) {
        let rb = max(min(REFR_BAND, hw), 0.05);
        let D = profile(clamp(-ds.y / rb, 0.0, 1.0));
        // Where the arrow is narrower than the band (tip, tail end) it bends
        // less, so a letter under the tip is not dragged into a blot.
        let thin0 = clamp(hw / REFR_BAND, 0.0, 1.0);
        let thin = thin0 * thin0;
        let shift = (-grad * (refraction() * thin * D) + sway * smoothstep(0.0, 1.2, depth)) * ppu;
        let at = p + shift;
        // Frost follows the bending: full at the rim, a tenth of it mid-body.
        let fr = frost() * mix(0.1, 1.0, D) * mix(0.4, 1.0, thin0);
        var bent = page_at(at);
        if (fr * ppu > 0.25) {
            bent = frosted_at(at, fr * ppu);
        }
        rgb = base + bent - page_at(p);
        let l = luma(rgb);
        rgb = max(vec3f(l) + (rgb - vec3f(l)) * saturation(), vec3f(0.0));
        // Veil: text under the glass is lifted toward the page tone instead
        // of smearing into dark blotches. Only darker-than-page pixels move.
        rgb = mix(rgb, max(rgb, page_mean), clamp(veil_k() * lightp0 * mix(1.0, 1.6, D) * mix(1.5, 1.0, thin0), 0.0, 1.0));
    }

    // Absorption: glass seen at a grazing angle is denser, so the path grows
    // toward the rim; also denser on the lit flank, clearer where light pools.
    let path = max(0.55 * (1.0 - clear_k() * lightp0) + rim_k() * rimw * (1.0 + 0.30 * (breathe - 1.0)) + shade() * lit * 1.2 - glow_k * far * 0.5, 0.04);
    var col = rgb * pow(max(smoke, vec3f(1e-4)), vec3f(path * dens_k));

    // Scatter: a cool milk inside the glass, mostly toward the rim.
    let haze_a = clamp(haze_k * (0.45 + 0.55 * rim_k() * rimw + glow_k * far * 1.1 - shade() * lit * 0.4), 0.0, 0.92);
    col = mix(col, milk, haze_a);
    // Over a saturated page the whole body lifts evenly (no gradient, so no
    // glow at the bottom): the colour under it pales, white on it stays white.
    col = mix(col, milk * vec3f(0.69, 1.0, 1.0), clamp(lift_k() * chroma, 0.0, 0.9));
    // Over a mid-grey or dark page the body lifts evenly, so it never sits
    // at the page's own brightness.
    col = mix(col, milk, clamp(dark_lift() * dim * (1.0 - chroma), 0.0, 0.9));
    // Caustic: light pooling on the far inner side.
    col += milk * glow_k * pow(far, 1.4) * 0.30 * breathe;

    // The exact normal flips on the arrow's medial axis. Lighting that
    // reaches deeper than a unit follows the softened field instead, whose
    // gradient shrinks to zero there, so the wide rim light has no crease.
    let n_in = mix(n_out, grad, smoothstep(0.3, 1.8, depth));
    let facing = smoothstep(0.05, 0.95, dot(n_in, L2));
    let facing_e = smoothstep(-0.45, 0.95, dot(n_out, L2));
    let bounce = smoothstep(0.30, 1.0, dot(n_in, -L2));

    // Edge: the glass turns away from the eye and darkens a little, mostly on
    // the sides that do not face the light. Neutral, so it adds no colour.
    // Over a light page no highlight can show, so there the edge carries the
    // silhouette on every side, the lit one included.
    let lightp = select(0.5, max(bias, 0.0), sampled);
    let edge_a = edge_k() * (1.0 + 0.5 * chroma + 1.0 * lightp) * (1.0 - 0.7 * facing_e * (1.0 - lightp));
    col *= vec3f(1.0) - edge_a * exp(-depth / 0.8) * vec3f(1.0, 0.95, 0.86);

    // Rim light: no line. It starts at the rim and feathers inward over
    // `spec_width`. It is held back at the very tip, where both edges face
    // the light at once and would add up to a dot.
    let tip_d = length(q - HOT);
    let tip_hold = mix(0.70, 1.0, smoothstep(1.5, 6.0, tip_d));
    let along = mix(1.0, 0.45, smoothstep(6.0, 20.0, tip_d));
    let feather = max(spec_width(), 1.5 / ppu);
    let fb = 1.0 - smoothstep(0.0, feather, depth);
    let rim = fb * fb * (pow(facing, 0.8) * tip_hold * along + 0.10 * bounce) * spec_k;
    // Shoulder light: one long soft light lying just inside the upper edge,
    // from behind the tip toward the wing. Positional on purpose: a lobe
    // driven by the normal creases along the arrow's spine and draws a
    // second contour. At rest it slides a little along the edge.
    let sv = q - (HOT + SHOULDER_DIR * (8.0 + 3.0 * idle * sin(ph)) + SHOULDER_IN * 1.9);
    let sa = dot(sv, SHOULDER_DIR) / 5.2;
    let sb = dot(sv, SHOULDER_IN) / 1.15;
    let lit_shoulder = max(dot(-SHOULDER_IN, vec2f(cos(light_angle()), sin(light_angle()))), 0.0);
    let sheen = exp(-(sa * sa + sb * sb)) * smoothstep(0.0, 1.1, depth) * glint_k() * lit_shoulder
        * (1.0 - 0.45 * max(bias, 0.0)) * breathe;
    col += vec3f(1.0) * (rim * 0.85 + sheen);
    // Press: the glass lights up from within.
    col += milk * press_f * 0.10;

    col *= 1.0 - 0.16 * lightp0 * (1.0 - chroma);
    return mix(bg, col, cover * op);
}

// ---------------------------------------------------------------- compose

// The page assumed under the cursor while no backdrop is available.
const ASSUMED = vec3f(0.5);
// Step in `base` that measures how much of the page shows through.
const PROBE = 0.25;

// The glass over the live page, premultiplied, in the surface's encoded
// (sRGB) space, which is where the system blends it over the page.
fn over(p: vec2f, sampled: bool) -> vec4f {
    var seen = ASSUMED;
    if (sampled) {
        seen = page_at(p);
    }
    let lit = glass(p, seen, seen, sampled);
    let probed = glass(p, seen + PROBE, seen, sampled);
    // The share of the page that shows through, as the encoded blend needs it.
    let through = pow(clamp(luma(probed - lit) / PROBE, 0.0, 1.0), 1.0 / 2.2);
    let own = linear_to_srgb(clamp(lit, vec3f(0.0), vec3f(1.0))) - through * linear_to_srgb(seen);
    return vec4f(clamp(own, vec3f(0.0), vec3f(1.0)), 1.0 - through);
}

fn sd_round_box(p: vec2f, half_size: vec2f, r: f32) -> f32 {
    let q = abs(p) - half_size + r;
    return length(max(q, vec2f(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

// The target element's outline: a thin line of the glass's blue.
fn outline(p: vec2f) -> vec4f {
    let k = f.outline_k.x;
    if (k <= 0.0) {
        return vec4f(0.0);
    }
    let pt = f.outline_k.y;
    let half_size = f.outline.zw * 0.5;
    let d = sd_round_box(p - (f.outline.xy + half_size), half_size, 4.0 * pt);
    let line = 1.0 - smoothstep(0.75 * pt - 0.5, 0.75 * pt + 0.5, abs(d + 0.75 * pt));
    let a = line * 0.7 * k * opacity();
    return vec4f(tint_srgb() * vec3f(0.45, 0.62, 0.95) * a, a);
}

@fragment
fn fs(@builtin(position) frag: vec4f) -> @location(0) vec4f {
    let p = frag.xy;
    let mixk = f.view.w;
    var cursor = vec4f(0.0);
    if (mixk <= 0.0) {
        cursor = over(p, false);
    } else if (mixk >= 1.0) {
        cursor = over(p, true);
    } else {
        cursor = mix(over(p, false), over(p, true), mixk);
    }
    // The cursor lies over the outline.
    return cursor + outline(p) * (1.0 - cursor.a);
}
