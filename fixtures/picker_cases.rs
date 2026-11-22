// A click passes through the decoration and reaches a button in the top layer.
pub const HIT_TARGETS: [(&str, &str, &str); 2] = [
    ("overlaid", "Under glass", "button clicked"),
    ("modal", "In dialog", "dialog clicked"),
];
