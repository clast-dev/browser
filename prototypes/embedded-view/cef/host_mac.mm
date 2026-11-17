// Throwaway prototype for #616: one CEF (Chromium) browser as a child view of
// a plain AppKit window that has its own native sidebar. Driven over stdin by
// ../measure.py; see ../README.md for the line protocol. Structure follows
// CEF's tests/cefsimple (BSD), reduced to what the measurement needs.
#import <Cocoa/Cocoa.h>
#import <objc/runtime.h>

#include <unistd.h>

#include <iostream>
#include <sstream>
#include <string>
#include <vector>

#include "include/cef_app.h"
#include "include/cef_application_mac.h"
#include "include/cef_browser.h"
#include "include/cef_client.h"
#include "include/wrapper/cef_helpers.h"
#include "include/wrapper/cef_library_loader.h"

static void Say(const std::string& line) {
  std::cout << line << std::endl;
}

static double EpochMs() {
  return [[NSDate date] timeIntervalSince1970] * 1000;
}

@interface HostApplication : NSApplication <CefAppProtocol> {
  BOOL handlingSendEvent_;
}
@end

@implementation HostApplication
- (BOOL)isHandlingSendEvent {
  return handlingSendEvent_;
}
- (void)setHandlingSendEvent:(BOOL)value {
  handlingSendEvent_ = value;
}
- (void)sendEvent:(NSEvent*)event {
  CefScopedSendingEvent scoper;
  [super sendEvent:event];
}
@end

// Lets a click reach the page while the host window is not key; the
// measurement run never activates the app. Chromium's content view is a
// private class, so this replaces its method rather than subclassing.
static void AcceptFirstMouse() {
  Class view = NSClassFromString(@"RenderWidgetHostViewCocoa");
  Method method = class_getInstanceMethod(view, @selector(acceptsFirstMouse:));
  CHECK(method);
  method_setImplementation(method, imp_implementationWithBlock(^BOOL(id, NSEvent*) {
                             return YES;
                           }));
}

// Target for a sidebar button, and the window's delegate so its close button
// runs the browser shutdown; AppKit needs an Objective-C object for both.
@interface PageButtonTarget : NSObject <NSWindowDelegate>
@property(nonatomic, copy) void (^action)(void);
@property(nonatomic, copy) BOOL (^shouldClose)(void);
@property(nonatomic, copy) void (^willClose)(void);
- (void)fire:(id)sender;
@end

@implementation PageButtonTarget
- (void)fire:(id)sender {
  self.action();
}
- (BOOL)windowShouldClose:(NSWindow*)sender {
  return self.shouldClose();
}
- (void)windowWillClose:(NSNotification*)notification {
  self.willClose();
}
@end

// A short button title: the last path segment, else the host.
static NSString* PageTitle(const std::string& page) {
  NSURL* url = [NSURL URLWithString:@(page.c_str())];
  NSString* last = url.lastPathComponent;
  return (last.length > 1) ? last : (url.host ?: @(page.c_str()));
}

class Host : public CefClient,
             public CefDisplayHandler,
             public CefLifeSpanHandler,
             public CefLoadHandler {
 public:
  explicit Host(std::vector<std::string> pages) : pages_(std::move(pages)) {}

  CefRefPtr<CefDisplayHandler> GetDisplayHandler() override { return this; }
  CefRefPtr<CefLifeSpanHandler> GetLifeSpanHandler() override { return this; }
  CefRefPtr<CefLoadHandler> GetLoadHandler() override { return this; }

  void CreateWindow() {
    window_ = [[NSWindow alloc]
        initWithContentRect:NSMakeRect(60, 60, 1100, 720)
                  styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable |
                            NSWindowStyleMaskResizable |
                            NSWindowStyleMaskMiniaturizable
                    backing:NSBackingStoreBuffered
                      defer:NO];
    window_.title = @"Host app - CEF child view";
    window_.releasedWhenClosed = NO;
    CefRefPtr<Host> host = this;
    window_delegate_ = [[PageButtonTarget alloc] init];
    window_delegate_.shouldClose = ^BOOL {
      return host->ShouldClose();
    };
    // CEF finishes closing a child browser only when its view is torn down
    // (cef_life_span_handler.h, DoClose). A closed window is not destroyed
    // while this class holds it, so remove the browser's view here.
    window_delegate_.willClose = ^{
      if (host->browser_) {
        NSView* view =
            (__bridge NSView*)host->browser_->GetHost()->GetWindowHandle();
        [view removeFromSuperview];
      }
    };
    window_.delegate = window_delegate_;
    NSView* content = window_.contentView;

    NSStackView* sidebar = [[NSStackView alloc]
        initWithFrame:NSMakeRect(0, 0, 200, content.bounds.size.height)];
    sidebar.orientation = NSUserInterfaceLayoutOrientationVertical;
    sidebar.alignment = NSLayoutAttributeLeading;
    sidebar.edgeInsets = NSEdgeInsetsMake(16, 12, 16, 12);
    sidebar.autoresizingMask = NSViewHeightSizable;
    [sidebar addArrangedSubview:[NSTextField labelWithString:@"Native sidebar (AppKit)"]];
    CefRefPtr<Host> self = this;
    for (const std::string& page : pages_) {
      PageButtonTarget* target = [[PageButtonTarget alloc] init];
      std::string url = page;
      target.action = ^{
        self->Load(url);
      };
      [targets_ addObject:target];
      [sidebar addArrangedSubview:[NSButton buttonWithTitle:PageTitle(page)
                                                     target:target
                                                     action:@selector(fire:)]];
    }
    [content addSubview:sidebar];

    // The view CEF parents its browser view into, filling the rest.
    NSRect rest = NSMakeRect(200, 0, content.bounds.size.width - 200,
                             content.bounds.size.height);
    container_ = [[NSView alloc] initWithFrame:rest];
    container_.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
    [content addSubview:container_];

    CefWindowInfo info;
    info.SetAsChild((__bridge void*)container_,
                    CefRect(0, 0, rest.size.width, rest.size.height));
    // A browser parented into a foreign view uses the Alloy runtime style;
    // Chrome style brings Chrome's own window UI.
    info.runtime_style = CEF_RUNTIME_STYLE_ALLOY;
    CefBrowserSettings settings;
    load_start_ = EpochMs();
    CefBrowserHost::CreateBrowser(info, this, "about:blank", settings, nullptr,
                                  nullptr);
    // Show without activating, so the measurement run does not take focus.
    [window_ orderFrontRegardless];
  }

  void OnAfterCreated(CefRefPtr<CefBrowser> browser) override {
    browser_ = browser;
    NSView* view = (__bridge NSView*)browser->GetHost()->GetWindowHandle();
    view.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
  }

  // One tab only: popups (target=_blank, window.open) are not opened.
  bool OnBeforePopup(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, int,
                     const CefString&, const CefString&,
                     CefLifeSpanHandler::WindowOpenDisposition, bool,
                     const CefPopupFeatures&, CefWindowInfo&,
                     CefRefPtr<CefClient>&, CefBrowserSettings&,
                     CefRefPtr<CefDictionaryValue>&, bool*) override {
    return true;
  }

  void OnBeforeClose(CefRefPtr<CefBrowser>) override {
    browser_ = nullptr;
    CefQuitMessageLoop();
  }

  void OnLoadEnd(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame> frame,
                 int) override {
    if (!frame->IsMain()) {
      return;
    }
    // The startup about:blank load is not reported; READY follows it, so the
    // driver's first LOADED line answers its first load command.
    if (!ready_) {
      ready_ = true;
      std::ostringstream ready;
      ready << "READY pid=" << getpid() << " window=" << window_.windowNumber;
      Say(ready.str());
      ReadCommands();
      return;
    }
    // A failed load also ends here; OnLoadError already answered it.
    if (load_failed_) {
      load_failed_ = false;
      return;
    }
    std::ostringstream out;
    out << "LOADED " << static_cast<long>(EpochMs() - load_start_) << " "
        << frame->GetURL().ToString();
    Say(out.str());
  }

  void OnLoadError(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame> frame,
                   ErrorCode code, const CefString& text,
                   const CefString&) override {
    if (frame->IsMain() && code != ERR_ABORTED) {
      load_failed_ = true;
      Say("FAILED " + text.ToString());
    }
  }

  // The latency page reports through console.log; see pages/latency.html.
  bool OnConsoleMessage(CefRefPtr<CefBrowser>, cef_log_severity_t,
                        const CefString& message, const CefString&,
                        int) override {
    std::string text = message.ToString();
    if (text.rfind("LAT ", 0) == 0) {
      std::ostringstream ack;
      ack << "{\"message\":\"" << text.substr(4) << "\",\"t\":" << std::fixed
          << EpochMs() << "}";
      acks_.push_back(ack.str());
    } else if (text.rfind("RESULTS ", 0) == 0) {
      Say("LATENCY {\"posted\":[" + Join(posted_) + "],\"acks\":[" +
          Join(acks_) + "],\"page\":" + text.substr(8) + "}");
    }
    return true;
  }

  void Handle(const std::string& line) {
    std::string command = line.substr(0, line.find(' '));
    std::string arg = line.find(' ') == std::string::npos
                          ? ""
                          : line.substr(line.find(' ') + 1);
    int count = 0;
    std::istringstream(arg) >> count;
    if (command == "load" && !arg.empty()) {
      Load(arg);
    } else if (command == "latency" && count > 0 && count <= 1000) {
      Latency(count);
    } else if (double w = 0, h = 0;
               command == "resize" && (std::istringstream(arg) >> w >> h) &&
               w > 0 && h > 0) {
      [window_ setContentSize:NSMakeSize(w, h)];
      Say("RESIZED");
    } else if (command == "quit") {
      Quit();
    } else {
      Say("UNKNOWN " + line);
    }
  }

 private:
  void Load(const std::string& url) {
    if (!browser_) {
      return;  // a sidebar click before the browser exists
    }
    load_start_ = EpochMs();
    browser_->GetMainFrame()->LoadURL(url);
  }

  // The window's close button takes the same path as the quit command: force
  // the browser closed and let the window close. CEF's own close request to
  // the window arrives here again and is allowed.
  bool ShouldClose() {
    if (browser_ && !closing_) {
      closing_ = true;
      browser_->GetHost()->CloseBrowser(true);
    }
    return true;
  }

  void Quit() {
    if (!browser_) {
      CefQuitMessageLoop();
      return;
    }
    ShouldClose();
    [window_ close];
  }

  static std::string Join(const std::vector<std::string>& items) {
    std::string out;
    for (size_t i = 0; i < items.size(); ++i) {
      out += (i ? "," : "") + items[i];
    }
    return out;
  }

  // Posts n key presses, then n clicks, through NSApp's event queue and
  // records when each was posted.
  void Latency(int n) {
    posted_.clear();
    acks_.clear();
    browser_->GetHost()->SetFocus(true);
    browser_->GetMainFrame()->ExecuteJavaScript(
        "document.getElementById('field').focus()", "", 0);
    Step(0, n);
  }

  void Step(int i, int n) {
    if (i == 2 * n) {
      dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 500 * NSEC_PER_MSEC),
                     dispatch_get_main_queue(), ^{
                       browser_->GetMainFrame()->ExecuteJavaScript(
                           "console.log('RESULTS ' + __latencyResults())", "",
                           0);
                     });
      return;
    }
    bool key = i < n;
    std::ostringstream entry;
    entry << "{\"kind\":\"" << (key ? "key" : "click") << "\",\"t0\":"
          << std::fixed << EpochMs() << "}";
    posted_.push_back(entry.str());
    key ? PostKey() : PostClick();
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 150 * NSEC_PER_MSEC),
                   dispatch_get_main_queue(), ^{
                     Step(i + 1, n);
                   });
  }

  void PostKey() {
    for (NSEventType type : {NSEventTypeKeyDown, NSEventTypeKeyUp}) {
      NSEvent* event = [NSEvent keyEventWithType:type
                                        location:NSZeroPoint
                                   modifierFlags:0
                                       timestamp:NSProcessInfo.processInfo.systemUptime
                                    windowNumber:window_.windowNumber
                                         context:nil
                                      characters:@"a"
                     charactersIgnoringModifiers:@"a"
                                       isARepeat:NO
                                         keyCode:0];
      [NSApp postEvent:event atStart:NO];
    }
  }

  void PostClick() {
    NSPoint point = [container_
        convertPoint:NSMakePoint(NSMidX(container_.bounds), NSMidY(container_.bounds))
              toView:nil];
    for (NSEventType type : {NSEventTypeLeftMouseDown, NSEventTypeLeftMouseUp}) {
      NSEvent* event = [NSEvent mouseEventWithType:type
                                          location:point
                                     modifierFlags:0
                                         timestamp:NSProcessInfo.processInfo.systemUptime
                                      windowNumber:window_.windowNumber
                                           context:nil
                                       eventNumber:0
                                        clickCount:1
                                          pressure:1];
      [NSApp postEvent:event atStart:NO];
    }
  }

  void ReadCommands() {
    CefRefPtr<Host> self = this;
    [NSThread detachNewThreadWithBlock:^{
      std::string line;
      while (std::getline(std::cin, line)) {
        std::string copy = line;
        dispatch_async(dispatch_get_main_queue(), ^{
          self->Handle(copy);
        });
      }
      dispatch_async(dispatch_get_main_queue(), ^{
        self->Quit();
      });
    }];
  }

  std::vector<std::string> pages_;
  NSWindow* window_ = nil;
  NSView* container_ = nil;
  PageButtonTarget* window_delegate_ = nil;
  NSMutableArray<PageButtonTarget*>* targets_ = [NSMutableArray array];
  CefRefPtr<CefBrowser> browser_;
  double load_start_ = 0;
  bool ready_ = false;
  bool load_failed_ = false;
  bool closing_ = false;
  std::vector<std::string> posted_;
  std::vector<std::string> acks_;

  IMPLEMENT_REFCOUNTING(Host);
};

class App : public CefApp, public CefBrowserProcessHandler {
 public:
  explicit App(CefRefPtr<Host> host) : host_(host) {}
  CefRefPtr<CefBrowserProcessHandler> GetBrowserProcessHandler() override {
    return this;
  }
  void OnContextInitialized() override {
    AcceptFirstMouse();
    host_->CreateWindow();
  }

  // Without this, Chromium asks the login Keychain for its cookie encryption
  // key and network loads wait on the permission prompt.
  void OnBeforeCommandLineProcessing(const CefString&,
                                     CefRefPtr<CefCommandLine> line) override {
    line->AppendSwitch("use-mock-keychain");
  }

 private:
  CefRefPtr<Host> host_;
  IMPLEMENT_REFCOUNTING(App);
};

int main(int argc, char* argv[]) {
  CefScopedLibraryLoader loader;
  if (!loader.LoadInMain()) {
    return 1;
  }
  CefMainArgs main_args(argc, argv);
  @autoreleasepool {
    [HostApplication sharedApplication];
    CHECK([NSApp isKindOfClass:[HostApplication class]]);
    [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];

    std::vector<std::string> pages;
    if (argc > 1) {
      std::istringstream list(argv[1]);
      for (std::string page; std::getline(list, page, ',');) {
        pages.push_back(page);
      }
    }
    CefRefPtr<Host> host(new Host(pages));

    CefSettings settings;
    settings.no_sandbox = true;
    NSString* cache = [NSTemporaryDirectory()
        stringByAppendingPathComponent:@"clast-embedded-cef"];
    CefString(&settings.root_cache_path) = cache.UTF8String;
    CefRefPtr<App> app(new App(host));
    if (!CefInitialize(main_args, settings, app.get(), nullptr)) {
      return CefGetExitCode();
    }
    CefRunMessageLoop();
    CefShutdown();
  }
  return 0;
}
