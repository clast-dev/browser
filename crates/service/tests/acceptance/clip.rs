//! Element clips from a real Chromium session, over the owner SDK.

use std::time::Duration;

use clast_browser_sdk::{
    Area, DriveInput, Endpoint, ErrorCode, Gesture, Origin, Screenshot, Unit, Watch,
    WorkspaceEngine, WorkspaceOptions,
};

use super::{Service, decode, frame_as, ref_of};

const PAGE: &str = r#"<!doctype html>
<title>waiting for the picker</title>
<style>
  body { margin: 0; min-height: 4000px; background: rgb(222, 23, 73); }
  button { border: 0; padding: 0; }
  #target { position: absolute; left: 70px; top: 80px; width: 64px; height: 40px;
            background: rgb(12, 34, 56); color: white; }
  #target.clicked { background: rgb(20, 120, 54); }
  #target.away { top: 3000px; }
  #target.large { width: 88px; height: 56px; }
  .control { position: fixed; left: 240px; width: 80px; height: 36px; }
  #hide { top: 10px; }
  #show { top: 50px; }
  #resize { top: 90px; }
</style>
<button id="target" draggable="true">Capture</button>
<button class="control" id="hide">Hide</button>
<button class="control" id="show">Show</button>
<button class="control" id="resize">Resize and scroll</button>
<script>
  const target = document.querySelector('#target');
  target.addEventListener('dragstart', e => {
    e.dataTransfer.setData('text/plain', 'clip');
    document.title = 'dragging';
  });
  document.body.addEventListener('dragover', e => {
    e.preventDefault();
    document.body.style.background = e.clientX > 170 ? 'green' : 'blue';
  });
  document.body.addEventListener('drop', e => {
    e.preventDefault();
    document.title = e.dataTransfer.getData('text/plain');
  });
  target.addEventListener('click', () => target.classList.add('clicked'));
  document.querySelector('#hide').addEventListener('click', () => target.classList.add('away'));
  document.querySelector('#show').addEventListener('click', () => target.classList.remove('away'));
  document.querySelector('#resize').addEventListener('click', () => {
    target.classList.add('large');
    scrollTo(0, 40);
  });
  // The picker's host is in the shared DOM. Wait for it before the
  // driver's first click so an early click cannot operate the page.
  const ready = new MutationObserver(records => {
    if (records.some(record => Array.from(record.addedNodes).some(
        node => node instanceof HTMLElement && node.style.zIndex === '2147483647'))) {
      document.title = 'picker ready';
      ready.disconnect();
    }
  });
  ready.observe(document, { childList: true, subtree: true });
</script>"#;

fn click(x: f64, y: f64) -> DriveInput {
    DriveInput::Click {
        x,
        y,
        count: 1,
        extend: false,
    }
}

fn check_crop(shot: &Screenshot, size: (u32, u32), color: [u8; 3]) {
    let (width, height, pixels) = decode(&shot.png);
    assert_eq!((width, height), size);
    assert_eq!(pixels[0], color);
    assert_eq!(pixels[width as usize - 1], color);
    assert_eq!(pixels[pixels.len() - width as usize], color);
    assert_eq!(*pixels.last().unwrap(), color);
}

fn clip_pointer(shot: &Screenshot) -> Option<[f64; 3]> {
    shot.element.as_ref().expect("clip geometry").pointer
}

#[tokio::test]
async fn owner_element_clip_tracks_real_chromium_input_and_refuses_other_content() {
    let service = Service::start().await;
    let dir = service.state.path();
    let page = dir.join("clip.html");
    std::fs::write(&page, PAGE).unwrap();
    let endpoint = Endpoint {
        socket: service.socket.clone(),
        state_dir: Some(dir.join("state")),
        token: None,
        host_token: None,
    };
    let mut driver = endpoint.driver().await.unwrap();
    let grant = driver
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let session = grant.workspace;
    let mut agent = clast_browser_sdk::Client::connect(&endpoint.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent
        .open_tab(Some(&format!("file://{}", page.display())))
        .await
        .unwrap();

    let mut sampler = endpoint.driver().await.unwrap();
    let watcher = endpoint.driver().await.unwrap();
    let mut watch = Watch::open(watcher, &session, &tab).await.unwrap();
    let viewport = frame_as(&mut watch, clast_browser_sdk::FrameFormat::Png)
        .await
        .css_size
        .unwrap();
    let pick = sampler.browser().pick_clip(&session, &tab);
    let click_when_ready = async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while agent.tab_info(&tab).await.unwrap().title.text != "picker ready" {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the picker mounted before input");
        driver
            .browser()
            .drive(&session, &tab, click(80., 90.))
            .await
            .unwrap();
    };
    let (picked, ()) = tokio::join!(pick, click_when_ready);
    let (reference, revision) = picked.unwrap();
    let rejected = agent
        .screenshot_of(&tab, Area::Recording(reference.clone()))
        .await
        .unwrap_err();
    assert_eq!(rejected.code(), Some(ErrorCode::Forbidden), "{rejected}");

    let first = sampler
        .browser()
        .clip_frame(&session, &tab, &reference)
        .await
        .unwrap();
    assert_eq!(first.revision, revision);
    check_crop(&first, (64, 40), [12, 34, 56]);
    assert_eq!(clip_pointer(&first), None);

    driver
        .browser()
        .drive_hover(&session, &tab, [87., 100.])
        .await
        .unwrap();
    let hover = sampler
        .browser()
        .clip_frame(&session, &tab, &reference)
        .await
        .unwrap();
    assert_eq!(hover.png, first.png, "only the pointer moved");
    assert_eq!(clip_pointer(&hover), Some([17., 20., 0.]));

    driver
        .browser()
        .drive(&session, &tab, click(105., 101.))
        .await
        .unwrap();
    let clicked = sampler
        .browser()
        .clip_frame(&session, &tab, &reference)
        .await
        .unwrap();
    check_crop(&clicked, (64, 40), [20, 120, 54]);
    assert_eq!(clip_pointer(&clicked), Some([35., 21., 1.]));
    // The screencast can echo a crop during capture. The person must
    // still see a viewport and be able to click outside the element.
    assert!(viewport[0] > 260. && viewport[1] > 120.);
    loop {
        let live = frame_as(&mut watch, clast_browser_sdk::FrameFormat::Png).await;
        assert_eq!(live.css_size, Some(viewport));
        let (width, _, pixels) = decode(&live.image);
        assert_eq!(pixels[0], [222, 23, 73], "crop leaked into the viewport");
        assert!(width > 260);
        // Until the click shows. Clips keep the watch on PNG by then, so the
        // next JPEG is of this page or a later one.
        if pixels[82 * width as usize + 72] == [20, 120, 54] {
            break;
        }
    }
    driver
        .browser()
        .drive(
            &session,
            &tab,
            DriveInput::Down {
                x: 110.,
                y: 108.,
                count: 1,
            },
        )
        .await
        .unwrap();
    let before_drag = frame_as(&mut watch, clast_browser_sdk::FrameFormat::Jpeg).await;
    assert_eq!(super::jpeg_size(&before_drag.image), viewport);
    for x in [130., 160., 190.] {
        driver
            .browser()
            .drive(
                &session,
                &tab,
                DriveInput::Move {
                    x,
                    y: 108.,
                    pressed: true,
                },
            )
            .await
            .unwrap();
        let held = sampler
            .browser()
            .clip_frame(&session, &tab, &reference)
            .await;
        assert_eq!(
            held.err().and_then(|e| e.code()),
            Some(ErrorCode::NotInteractable)
        );
        tokio::time::sleep(Duration::from_millis(170)).await;
    }
    // The press wakes the watch, which can start its stream over and send the
    // picture from before the drag once more (#700).
    let feedback = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = frame_as(&mut watch, clast_browser_sdk::FrameFormat::Jpeg).await;
            if frame.image != before_drag.image {
                return frame;
            }
        }
    })
    .await
    .expect("drag feedback froze");
    assert_eq!(super::jpeg_size(&feedback.image), viewport);
    driver
        .browser()
        .drive(
            &session,
            &tab,
            DriveInput::Up {
                x: 190.,
                y: 108.,
                count: 1,
            },
        )
        .await
        .unwrap();
    assert_eq!(agent.tab_info(&tab).await.unwrap().title.text, "clip");
    let resumed = frame_as(&mut watch, clast_browser_sdk::FrameFormat::Png).await;
    assert_eq!(resumed.css_size, Some(viewport));
    sampler
        .browser()
        .clip_frame(&session, &tab, &reference)
        .await
        .unwrap();
    drop(watch);

    driver
        .browser()
        .drive(&session, &tab, click(260., 20.))
        .await
        .unwrap();
    let offscreen = sampler
        .browser()
        .clip_frame(&session, &tab, &reference)
        .await
        .unwrap_err();
    assert_eq!(
        offscreen.code(),
        Some(ErrorCode::NotInteractable),
        "{offscreen}"
    );
    driver
        .browser()
        .drive(&session, &tab, click(260., 60.))
        .await
        .unwrap();
    let returned = sampler
        .browser()
        .clip_frame(&session, &tab, &reference)
        .await
        .unwrap();
    check_crop(&returned, (64, 40), [20, 120, 54]);
    assert_eq!(clip_pointer(&returned), None, "outside the element");

    driver
        .browser()
        .drive(&session, &tab, DriveInput::Scale { scale: 2. })
        .await
        .unwrap();
    driver
        .browser()
        .drive(&session, &tab, click(260., 100.))
        .await
        .unwrap();
    driver
        .browser()
        .drive_hover(&session, &tab, [98., 54.])
        .await
        .unwrap();
    let large = sampler
        .browser()
        .clip_frame(&session, &tab, &reference)
        .await
        .unwrap();
    check_crop(&large, (88, 56), [20, 120, 54]);
    assert_eq!(large.element.as_ref().unwrap().scale, 1.);
    assert_eq!(
        clip_pointer(&large).map(|[x, y, _]| [x, y]),
        Some([28., 14.])
    );

    driver.browser().drive_end(&session, &tab).await.unwrap();
    let snapshot = agent.snapshot(&tab).await.unwrap();
    let fresh = ref_of(&snapshot.content.text, "Capture");
    assert_ne!(fresh, reference, "ordinary refs are retired at hand back");
    agent
        .pointer(
            &tab,
            &fresh,
            Gesture::Hover { x: 43., y: 25. },
            Origin::Border,
            Unit::Px,
        )
        .await
        .unwrap();
    let agent_hover = sampler
        .browser()
        .clip_frame(&session, &tab, &reference)
        .await
        .unwrap();
    check_crop(&agent_hover, (88, 56), [20, 120, 54]);
    assert_eq!(
        clip_pointer(&agent_hover).map(|[x, y, _]| [x, y]),
        Some([43., 25.])
    );

    agent
        .pointer(
            &tab,
            &fresh,
            Gesture::Down { x: 43., y: 25. },
            Origin::Border,
            Unit::Px,
        )
        .await
        .unwrap();
    let held = sampler
        .browser()
        .clip_frame(&session, &tab, &reference)
        .await;
    agent
        .pointer(
            &tab,
            &fresh,
            Gesture::Up { x: 43., y: 25. },
            Origin::Border,
            Unit::Px,
        )
        .await
        .unwrap();
    assert_eq!(
        held.err().and_then(|e| e.code()),
        Some(ErrorCode::NotInteractable)
    );
    sampler
        .browser()
        .clip_frame(&session, &tab, &reference)
        .await
        .unwrap();

    agent.navigate(&tab, "about:blank").await.unwrap();
    let stale = sampler
        .browser()
        .clip_frame(&session, &tab, &reference)
        .await
        .unwrap_err();
    assert_eq!(stale.code(), Some(ErrorCode::StaleRef), "{stale}");
}
