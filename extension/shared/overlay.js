// A small Download button on the videos of one site, when asked for.
//
// # Nothing runs until somebody asks
//
// This is not in `content_scripts` in the manifest, and the build refuses a
// manifest that puts it there. A declared content script runs on every page
// that matches, from the moment the extension is installed, for ever --
// which for a feature almost nobody uses means an extension reading pages
// it was never needed on.
//
// Instead the background registers this with `scripting.registerContentScripts`
// for one origin, after the user has granted access to that origin, because
// they pressed a button in the popup while looking at it. Revoking the
// permission unregisters it. So on a browser where nobody has asked, this
// file is a file in the extension folder and nothing more.
//
// # What it does on a page
//
// Finds <video> elements, works out whether each has an address that could
// actually be downloaded, and puts a button over the ones that do. The
// button sends that one address to the background. It reads nothing else,
// writes nothing to the page's own DOM beyond one container of its own, and
// sends nothing anywhere unless the button is pressed.
//
// # Most video on the web has no address of its own
//
// A player using Media Source Extensions sets `video.src` to a `blob:` URL
// that exists only inside that page: there is nothing at the other end of
// it for anything else to fetch. That is how YouTube and most commercial
// players work. What can be sent is the address of the page, which the app
// gives to yt-dlp to find the video behind. So the button is there on those
// too. This used to say "this player streams in pieces" and offer nothing,
// on exactly the sites anybody would switch it on for.
//
// # Nor is the page always the video's own
//
// A front page, a search and a channel play a preview of whatever the mouse is
// on. The page there is a list, and the video is where the preview links to.

(() => {
  // Registered scripts are re-injected on every navigation, and a
  // single-page app can navigate without a reload. Without this guard a
  // second copy would start a second observer and a second set of buttons.
  if (window.__divinepulseOverlay) return;
  window.__divinepulseOverlay = true;

  const api = globalThis.browser ?? globalThis.chrome;
  if (!api?.runtime?.sendMessage) return;

  /** How often a burst of DOM changes may trigger a rescan. */
  const RESCAN_MS = 400;
  /** Smaller than this and the button would cover the video. */
  const SMALLEST = 160;

  // One container for everything this adds, in a shadow root: the page
  // cannot restyle what it cannot select, and nothing here can leak into
  // the page's own styles.
  const host = document.createElement("div");
  host.style.cssText = "position:absolute;top:0;left:0;width:0;height:0;z-index:2147483647";
  const shade = host.attachShadow({ mode: "closed" });
  const sheet = document.createElement("style");
  sheet.textContent = `
    .pill {
      position: absolute;
      display: flex;
      align-items: center;
      gap: 6px;
      padding: 6px 10px;
      color: #fff;
      background: rgba(17, 20, 26, 0.86);
      border: 1px solid rgba(255, 255, 255, 0.18);
      border-radius: 8px;
      font: 500 12px/1 system-ui, sans-serif;
      /* The host is a zero-width anchor, so without this the pill
         shrink-wraps to the narrowest box the words will fit in and the
         label comes out one word per line. */
      white-space: nowrap;
      overflow: hidden;
      box-sizing: border-box;
      cursor: pointer;
      pointer-events: auto;
    }
    .pill[disabled] { cursor: default; opacity: 0.75; }
    /* The display above would otherwise win over the attribute, and every
       thumbnail that plays on hover would carry a button bigger than it. */
    .pill[hidden] { display: none; }
    .pill:not([disabled]):hover { background: rgba(37, 99, 235, 0.92); }
  `;
  shade.append(sheet);

  /**
   * The address of a video, or of the page it is on, or why there is none.
   *
   * `currentSrc` rather than the `src` attribute: a <video> with <source>
   * children has no src of its own, and the browser has already decided
   * which child it is playing.
   */
  function addressOf(video) {
    const src = video.currentSrc || video.src || "";
    // Nothing until it is played, which is how YouTube's waits when it is not
    // allowed to start by itself. The page is the answer either way.
    if (!src) return { page: pageOf(video) };
    // See the header: there is nothing at the other end of these for
    // anything outside the page to fetch, so it is the page that goes.
    if (src.startsWith("blob:") || src.startsWith("data:") || src.startsWith("mediasource:")) {
      return { page: pageOf(video) };
    }
    if (!/^https?:/i.test(src)) return { why: "not a web address" };
    return { url: src };
  }

  /**
   * The address of the page about a video: what it links to if it is a
   * preview, and otherwise the page it is on.
   *
   * Only a link the video is inside of, and only within the same site. One
   * beside it is a guess, and one leading away is an advertisement.
   */
  function pageOf(video) {
    const link = video.closest("a[href]");
    if (!link || !/^https?:$/.test(link.protocol) || link.host !== location.host) {
      return location.href;
    }
    return link.href;
  }

  /**
   * The part of the page a video can be seen in, or is about to be.
   *
   * Not the same as where the video is. YouTube previews a Short in a player
   * taller than its card and lets the card cut off both ends, so a button on
   * the corner of the video was above the card, where reaching for it meant
   * leaving the card and losing the preview. And it keeps a video that has not
   * been played one full height above the player, out of sight altogether;
   * then it is the player that counts.
   */
  function boxOf(video) {
    const own = video.getBoundingClientRect();
    let seen = { left: own.left, top: own.top, right: own.right, bottom: own.bottom };
    let position = getComputedStyle(video).position;
    for (
      let around = video.parentElement;
      around && around !== document.body && position !== "fixed";
      around = around.parentElement
    ) {
      const style = getComputedStyle(around);
      // What is placed absolutely is not cut off by what it is not placed in.
      const holds = style.position !== "static" || style.transform !== "none";
      if (position === "absolute" && !holds) continue;
      position = style.position;
      if (style.overflowX === "visible" && style.overflowY === "visible") continue;
      const box = around.getBoundingClientRect();
      // Closed up, which is not the edge of anything.
      if (box.width < SMALLEST || box.height < 60) continue;
      const left = Math.max(seen.left, box.left);
      const top = Math.max(seen.top, box.top);
      const right = Math.min(seen.right, box.right);
      const bottom = Math.min(seen.bottom, box.bottom);
      seen = left < right && top < bottom ? { left, top, right, bottom } : box;
    }
    return { left: seen.left, top: seen.top, width: seen.right - seen.left, height: seen.bottom - seen.top };
  }

  /**
   * Where a pill sits: the top-left inside of its video, in page
   * coordinates.
   *
   * Page coordinates rather than viewport ones, which is what makes
   * scrolling free: `getBoundingClientRect().top` falls by exactly as much
   * as `scrollY` rises, so the sum does not change while the page scrolls
   * and the pill travels with its video without anything being told to
   * move it.
   */
  function place(pill, video) {
    const box = boxOf(video);
    pill.style.left = `${Math.round(box.left + window.scrollX + 10)}px`;
    // Under the row of buttons a tall player has along its top, where a wide
    // one has nothing. The Shorts page keeps pause and sound there.
    const down = box.height > box.width && box.width >= 300 ? 70 : 10;
    pill.style.top = `${Math.round(box.top + window.scrollY + down)}px`;
    // Never past the far edge either: a Short is narrower than the words.
    pill.style.maxWidth = `${Math.max(0, Math.round(box.width - 20))}px`;
    if (!busy.has(pill)) label(pill, box.width);
    // Hidden rather than removed when the video is off screen or collapsed,
    // so scrolling back does not mean waiting for the next rescan.
    pill.hidden =
      box.width < SMALLEST ||
      box.height < 60 ||
      video.checkVisibility?.({ visibilityProperty: true }) === false;
  }

  /** What an idle pill says, in as many words as there is room for. */
  function label(pill, width) {
    const words = pill.disabled
      ? pill.textContent
      : width < 230
        ? "Download"
        : "Download with DivinePulse";
    // Written only when it changes: this runs several times a second.
    if (pill.textContent !== words) pill.textContent = words;
    pill.title = pill.disabled ? "" : "Download with DivinePulse";
  }

  const pills = new Map();
  /** The pills saying how it went, which are not to be talked over. */
  const busy = new Set();

  // A player changes size without the window doing so: a wide view, a
  // sidebar closing, the page still arranging itself around it.
  const sizes = new ResizeObserver((entries) => {
    for (const { target } of entries) {
      const pill = pills.get(target);
      if (pill) place(pill, target);
    }
  });

  // And it can be moved without changing size, which is what happens to
  // YouTube's when it is played.
  const moves = new MutationObserver((records) => {
    for (const video of new Set(records.map((record) => record.target))) {
      const pill = pills.get(video);
      if (pill) place(pill, video);
    }
  });

  function pillFor(video) {
    let pill = pills.get(video);
    if (!pill) {
      pill = document.createElement("button");
      pill.className = "pill";
      pill.type = "button";
      shade.append(pill);
      pills.set(video, pill);
      sizes.observe(video);
      moves.observe(video, { attributes: true, attributeFilter: ["style", "class"] });
    }
    return pill;
  }

  async function send(event, pill, video) {
    // The page may have its own click handler on the player.
    event.preventDefault();
    event.stopPropagation();
    // Read now rather than when the button was made: a site keeps one player
    // and changes what is in it, YouTube's previews among them.
    const { url, page } = addressOf(video);
    busy.add(pill);
    pill.disabled = true;
    pill.textContent = "Sending…";
    try {
      const reply = await api.runtime.sendMessage(
        page
          ? { type: "grabPage", url: page }
          : { type: "grabVideo", url, pageUrl: location.href },
      );
      pill.textContent = reply?.ok ? "Sent to DivinePulse" : (reply?.reason ?? "Refused");
    } catch {
      pill.textContent = "DivinePulse is not running";
    }
    pill.title = pill.textContent;
    // Back to an offer after a moment: the same video may well be
    // worth sending again after a seek or a quality change.
    setTimeout(() => {
      busy.delete(pill);
      scan();
    }, 2500);
  }

  function scan() {
    const seen = new Set();
    for (const video of document.querySelectorAll("video")) {
      seen.add(video);
      const { why } = addressOf(video);
      const pill = pillFor(video);

      if (!busy.has(pill)) {
        pill.disabled = Boolean(why);
        if (why) pill.textContent = `DivinePulse: ${why}`;
        pill.onclick = why ? null : (event) => send(event, pill, video);
      }
      place(pill, video);
    }

    for (const [video, pill] of pills) {
      if (!seen.has(video)) {
        pill.remove();
        pills.delete(video);
        busy.delete(pill);
        sizes.unobserve(video);
      }
    }

    // Attached only once there is something to show. A page with no video
    // ends up with nothing added to it at all.
    if (pills.size && !host.isConnected) document.body?.append(host);
    if (!pills.size && host.isConnected) host.remove();
  }

  let pending = null;
  function soon() {
    if (pending) return;
    pending = setTimeout(() => {
      pending = null;
      scan();
    }, RESCAN_MS);
  }

  /** Whether a batch of mutations could have changed which videos exist. */
  function touchedAVideo(records) {
    for (const record of records) {
      for (const nodes of [record.addedNodes, record.removedNodes]) {
        for (const node of nodes) {
          if (node.nodeType !== 1) continue;
          if (node.tagName === "VIDEO" || node.querySelector?.("video")) return true;
        }
      }
    }
    return false;
  }

  // Throttled, and then filtered: a video page mutates constantly -- a
  // player rewrites its own controls several times a second -- so a
  // rescan on every batch would be this extension's own fault for being
  // slow. Almost none of those batches add or remove a video, and
  // checking that is a walk over a usually-empty node list.
  new MutationObserver((records) => {
    if (touchedAVideo(records)) soon();
  }).observe(document.documentElement, {
    childList: true,
    subtree: true,
  });
  // A player is usually on the page before it has anything to play, and what
  // it gets later arrives as a property, which is not a change to the page
  // and so not something the observer above is told. Without this a button
  // made for an empty player would go on sending the page after the player
  // had been given a file. These do not bubble, but they can be caught on the
  // way down.
  for (const loaded of ["loadstart", "loadedmetadata", "playing", "pause"]) {
    document.addEventListener(loaded, soon, { capture: true, passive: true });
  }
  // One player for every preview on a page is moved from card to card by
  // moving what it is in, which no observer of the video hears of. This
  // comes about four times a second, and only while something plays.
  document.addEventListener(
    "timeupdate",
    ({ target }) => {
      const pill = pills.get(target);
      if (pill) place(pill, target);
    },
    { capture: true, passive: true },
  );

  // -- Reaching for a button without leaving the video ----------------------
  //
  // The button is not inside the player, so to the page a mouse on it has
  // left the player -- and a preview that plays under the mouse is put away
  // at that, button and all. So the page is not told the mouse has left until
  // it has left the button too, for somewhere that is not the player.
  const untold = [];
  const isPill = (target) => target === host;

  function leaving(event) {
    if (!isPill(event.relatedTarget)) return;
    event.stopImmediatePropagation();
    untold.push({ target: event.target, event });
  }
  function entering(event) {
    if (!isPill(event.relatedTarget)) return;
    const at = untold.findIndex(
      (one) =>
        one.target === event.target &&
        one.event.type.replace("out", "over").replace("leave", "enter") === event.type,
    );
    // Back where it was, as far as the page knows. It never left.
    if (at < 0) return;
    untold.splice(at, 1);
    event.stopImmediatePropagation();
  }
  for (const kind of ["pointer", "mouse"]) {
    for (const how of ["out", "leave"]) window.addEventListener(kind + how, leaving, true);
    for (const how of ["over", "enter"]) window.addEventListener(kind + how, entering, true);
  }
  host.addEventListener("mouseleave", ({ relatedTarget: whereTo }) => {
    // After the browser has said where the mouse went, which comes next.
    setTimeout(() => {
      if (host.matches(":hover")) return;
      for (const { target, event } of untold.splice(0)) {
        const { type, bubbles, clientX, clientY, screenX, screenY } = event;
        const told = { bubbles, clientX, clientY, screenX, screenY, relatedTarget: whereTo };
        target.dispatchEvent(new event.constructor(type, { composed: true, view: window, ...told }));
      }
    });
  });
  // Nor is what the mouse does on the button any of the player's business.
  for (const type of ["pointerover", "mouseover", "pointermove", "mousemove", "pointerdown", "mousedown", "pointerup", "mouseup"]) {
    host.addEventListener(type, (event) => event.stopPropagation());
  }

  // There is no scroll handler, deliberately. There was one, and it
  // recomputed a position that scrolling cannot change -- a
  // `getBoundingClientRect` read and a style write per pill, forcing a
  // reflow each time round, dozens of times a second, on somebody else's
  // page, to arrive at the number already there. A resize does move a
  // video within the page, and fires rarely enough to answer directly.
  window.addEventListener(
    "resize",
    () => {
      for (const [video, pill] of pills) place(pill, video);
    },
    { passive: true },
  );

  scan();
})();
