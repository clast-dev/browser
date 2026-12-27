//! A page whose elements are hard to capture whole without scrolling it (#795,
//! #808).

/// Buttons of 80 by 60 with a blue border and a red fill. The person looks at
/// [100, 4304]: `edge` is cut by the top of the view, and `skipped`, `section`
/// and what `shadow` holds are not drawn out of view. `nested` is cut off by
/// two parts that scroll, `flipped` and `path` by one that shows upside down,
/// `tight` by one with a pixel to spare that starts on the right, and
/// `slotted` by one in a closed shadow root inside another. The page edits the
/// style of `unfiltered` as soon as someone else does.
pub const PAGE: &str = "data:text/html,<style>\
    *{margin:0} body{height:9000px;width:3000px}\
    button{all:unset;box-sizing:border-box;position:absolute;width:80px;height:60px;\
      background:rgb(255,0,0);border:5px solid rgb(0,0,255)}\
    .part{position:absolute;overflow:auto;width:200px;height:150px;scroll-behavior:smooth}\
    .part>div{position:relative;width:900px;height:2000px}\
    .insist{content-visibility:auto !important}\
    .bare{position:absolute;top:900px;width:80px;height:60px}\
    .unfiltered{content-visibility:auto;filter:none !important;width:80px;height:60px}\
    </style>\
    <button aria-label=top style='left:40px;top:30px'></button>\
    <div style='content-visibility:auto;position:absolute;top:200px;width:300px;height:200px'>\
      <button aria-label=skipped style='left:40px;top:30px'></button></div>\
    <div style='position:absolute;top:500px;width:300px;padding-top:100px'>\
      <div role=button aria-label=section tabindex=0 \
        style='content-visibility:auto;width:80px;height:60px'>\
        <button tabindex=-1 style='left:0;top:0'></button></div></div>\
    <div role=button aria-label=insisted tabindex=0 class=insist \
      style='position:absolute;top:800px;width:80px;height:60px;overflow-x:visible'>\
      <button tabindex=-1 style='left:0;top:0'></button></div>\
    <div role=button aria-label=bare tabindex=0 class='insist bare'>\
      <button tabindex=-1 style='left:0;top:0'></button></div>\
    <div role=button aria-label=mixed tabindex=0 class='insist mixed' \
      style='position:absolute;top:1000px;width:80px;height:60px;--y:visible;\
        overflow:var(--y) !important;overflow-x:visible !important'>\
      <button tabindex=-1 style='left:0;top:0'></button></div>\
    <div role=button aria-label=clipped tabindex=0 class='insist clipped' \
      style='position:absolute;top:1100px;width:80px;height:60px;--y:hidden;\
        overflow:var(--y) !important;overflow-x:clip !important'>\
      <button tabindex=-1 style='left:0;top:0'></button></div>\
    <div style='position:absolute;left:400px;top:500px;width:300px;padding-top:100px'>\
      <div role=button aria-label=unfiltered tabindex=0 class=unfiltered \
        style='--shown:visible;overflow:var(--shown) !important'>\
        <button tabindex=-1 style='left:0;top:0'></button></div></div>\
    <widget-card role=button aria-label=shadow tabindex=0 \
      style='position:absolute;left:400px;top:200px;width:80px;height:60px'></widget-card>\
    <button aria-label=edge style='left:140px;top:4270px'></button>\
    <button aria-label=aside style='left:2500px;top:8000px'></button>\
    <div class=part id=outer style='left:300px;top:4400px;width:300px;height:250px'><div>\
      <div class=part id=inner style='left:20px;top:900px'><div>\
        <button aria-label=nested style='left:500px;top:1200px'></button>\
        <button aria-label=fixed style='position:fixed;left:20px;top:300px'></button>\
      </div></div></div></div>\
    <div class=part id=list style='left:300px;top:4700px'><div>\
      <button aria-label=item style='left:500px;top:1200px'></button></div></div>\
    <form class=part style='left:600px;top:4400px;transform:scale(-1,-1)'><div>\
      <input name=scrollBy><input name=scrollTo><input name=animate>\
      <button aria-label=flipped style='left:500px;top:1200px'></button></div></form>\
    <div class=part style='left:1200px;top:4400px;offset-path:path(\"M0 0L-100 0\")'><div>\
      <button aria-label=path style='left:500px;top:1200px'></button></div></div>\
    <div class=part style='left:1500px;top:4400px;width:81px;height:61px;border:9px solid;\
      border-left-width:30px;direction:rtl'><div>\
      <button aria-label=tight style='left:500px;top:1200px'></button></div></div>\
    <div class=part style='left:900px;top:2350px;zoom:2'><div>\
      <button aria-label=zoomed style='left:1000px;top:2400px;zoom:.5'></button></div></div>\
    <slot-card style='position:absolute;left:900px;top:4400px'>\
      <button aria-label=slotted style='left:500px;top:1200px'></button></slot-card>\
    <form role=button aria-label=form tabindex=0 style='position:absolute;left:600px;top:200px;\
      width:80px;height:60px'><input type=hidden name=querySelectorAll>\
      <button tabindex=-1 style='left:0;top:0'></button></form>\
    <div class=part style='left:500px;top:4700px;width:200px;height:200px;transform:rotate(45deg)'>\
      <div><b role=button aria-label=turned tabindex=0 style='position:absolute;left:210px;top:90px;\
        width:20px;height:20px;background:rgb(0,200,0)'></b></div></div>\
    <script>\
      const root = document.querySelector('widget-card').attachShadow({mode: 'open'});\
      root.innerHTML = `<div style='content-visibility:auto;height:60px'><div style='box-sizing:\
        border-box;height:60px;background:rgb(255,0,0);border:5px solid rgb(0,0,255)'></div></div>`;\
      const card = document.querySelector('slot-card').attachShadow({mode: 'closed'});\
      card.innerHTML = `<slot-part><slot></slot></slot-part>`;\
      const part = card.firstChild.attachShadow({mode: 'closed'});\
      part.innerHTML = `<div style='position:relative;overflow:auto;width:200px;height:150px'>\
        <div style='width:900px;height:2000px'><slot></slot></div></div>`;\
      var panel = part.firstChild;\
      const own = document.querySelector('.unfiltered');\
      const watch = new MutationObserver(() => {\
        watch.disconnect(); own.style.setProperty('--seen', 1) });\
      watch.observe(own, {attributes: true})\
    </script>";

/// Where the page and three of its parts are scrolled to.
pub const SCROLLED: &str = "[scrollX, scrollY, outer.scrollLeft, outer.scrollTop, \
    inner.scrollLeft, inner.scrollTop, panel.scrollLeft, panel.scrollTop]";

/// Scrolls the page and those parts to where the person looks.
pub const SCROLL: &str = "scrollTo(100, 4304); panel.scrollTo(3, 5); \
    inner.scrollTo({left: 7, top: 11, behavior: 'instant'});";

/// Width, height and pixels, row by row.
pub fn decode(png: &[u8]) -> (u32, u32, Vec<[u8; 3]>) {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png))
        .read_info()
        .unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    let pixels = pixels[..info.buffer_size()].chunks(info.color_type.samples());
    let pixels = pixels.map(|p| [p[0], p[1], p[2]]).collect();
    (info.width, info.height, pixels)
}

/// Panics unless `png` is a whole button. On macOS a browser blends a little
/// across the edges of a part that a motion path turns; a picture off by a pixel
/// has the other colour.
pub fn assert_whole(png: &[u8], name: &str) {
    let (width, height, pixels) = decode(png);
    assert_eq!((width, height), (80, 60), "{name}");
    for (i, pixel) in pixels.into_iter().enumerate() {
        let (x, y) = (i % 80, i / 80);
        let border = !(5..75).contains(&x) || !(5..55).contains(&y);
        let want = if border { [0, 0, 255] } else { [255, 0, 0] };
        let near = pixel.iter().zip(want).all(|(p, w)| p.abs_diff(w) <= 32);
        assert!(near, "{name}: pixel {x},{y} is {pixel:?}, not {want:?}");
    }
}
