// Display the original player in the top layer of its existing Chromium view.
// A page without an eligible top-level video stays a regular floating tab.
(() => {
  const quit = "omasium-leave-floating-video";
  document.dispatchEvent(new Event(quit));
  if (!("showPopover" in HTMLElement.prototype) || document.fullscreenElement ||
      document.querySelector(":popover-open, dialog:modal")) return;

  const area = video => {
    const rect = video.getBoundingClientRect();
    const width = Math.min(innerWidth, rect.right) - Math.max(0, rect.left);
    const height = Math.min(innerHeight, rect.bottom) - Math.max(0, rect.top);
    return Math.max(0, width) * Math.max(0, height);
  };
  const video = Array.from(document.querySelectorAll("video"))
    .filter(v => !v.paused && !v.ended && v.readyState >= 2 && v.videoWidth &&
      !v.disablePictureInPicture && !v.hasAttribute("popover") && area(v) > 0 &&
      v.checkVisibility({opacityProperty: true, visibilityProperty: true}))
    .sort((a, b) => area(b) - area(a))[0];
  if (!video) return;

  const controls = video.controls;
  const sheet = new CSSStyleSheet();
  const marker = "data-omasium-floating-video";
  if (video.hasAttribute(marker)) return;
  sheet.replaceSync(`
    video[${marker}]:popover-open {
      position: fixed !important; inset: 0 !important;
      width: 100vw !important; height: 100vh !important;
      min-width: 0 !important; min-height: 0 !important;
      max-width: none !important; max-height: none !important;
      margin: 0 !important; padding: 0 !important; border: 0 !important;
      transform: none !important; object-fit: contain !important;
      background: black !important; pointer-events: auto !important;
    }
    video[${marker}]::backdrop { background: black !important; }
  `);
  const cleanup = () => {
    document.removeEventListener(quit, cleanup);
    window.removeEventListener("pagehide", cleanup);
    video.removeEventListener("toggle", onToggle);
    if (video.matches(":popover-open")) video.hidePopover();
    if (video.popover === "manual") video.removeAttribute("popover");
    video.removeAttribute(marker);
    if (!controls) video.controls = false;
    document.adoptedStyleSheets = document.adoptedStyleSheets.filter(s => s !== sheet);
  };
  const onToggle = event => {
    if (event.newState === "closed") cleanup();
  };
  try {
    document.addEventListener(quit, cleanup, {once: true});
    window.addEventListener("pagehide", cleanup, {once: true});
    video.addEventListener("toggle", onToggle);
    document.adoptedStyleSheets = [...document.adoptedStyleSheets, sheet];
    video.setAttribute(marker, "");
    video.controls = true;
    video.popover = "manual";
    video.showPopover();
    if (!video.matches(":popover-open")) cleanup();
  } catch {
    cleanup();
  }
})();
