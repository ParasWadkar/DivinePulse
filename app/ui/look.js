// How the window looks, settled before anything is drawn.
//
// A script of its own, loaded in the head and not as a module, because it has
// to run before the first paint: a light window that starts out dark for a
// frame flashes on every launch. Everything it sets is an attribute on the
// root element, and styles.css does the rest.
//
// Kept in this window's storage rather than the engine's settings. The engine
// also serves the command line, the browser extension and the web interface,
// and which theme this window uses means nothing to any of them.
(() => {
  const KEY = "appearance";
  const DEFAULTS = {
    theme: "windows",
    accent: "blue",
    density: "comfortable",
    speed: "bytes",
    motion: true,
    sweep: "slow",
  };
  const windowsIsDark = window.matchMedia("(prefers-color-scheme: dark)");

  function read() {
    try {
      return { ...DEFAULTS, ...JSON.parse(localStorage.getItem(KEY) ?? "{}") };
    } catch {
      // Storage can be refused, or hold something unreadable. The defaults
      // are a perfectly good window.
      return { ...DEFAULTS };
    }
  }

  function dress(look) {
    const root = document.documentElement.dataset;
    const chosen = look.theme === "light" || look.theme === "dark" ? look.theme : null;
    root.theme = chosen ?? (windowsIsDark.matches ? "dark" : "light");
    root.accent = look.accent;
    root.density = look.density;
    root.sweep = look.sweep;
  }

  function save(look) {
    dress(look);
    try {
      localStorage.setItem(KEY, JSON.stringify(look));
    } catch {
      // It holds for as long as the window is open, which is what can be
      // offered when nothing may be kept.
    }
  }

  // Windows can change its mind while the window is open: a schedule does it
  // every evening.
  windowsIsDark.addEventListener("change", () => {
    dress(read());
    window.dispatchEvent(new Event("look"));
  });

  dress(read());
  window.appearance = { read, save };
})();
