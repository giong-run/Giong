// giong.run: small behaviours. Every page reads fine without any of them.
(function () {
  "use strict";
  var root = document.documentElement;

  // 1. Light or dark. The page follows the system until someone picks; the choice is
  //    remembered in this browser only.
  var themeBtn = document.querySelector(".theme");
  if (themeBtn) {
    themeBtn.hidden = false;
    themeBtn.addEventListener("click", function () {
      var set = root.getAttribute("data-theme");
      var dark = set ? set === "dark" : !window.matchMedia("(prefers-color-scheme: light)").matches;
      var next = dark ? "light" : "dark";
      root.setAttribute("data-theme", next);
      try { localStorage.setItem("giong-theme", next); } catch (e) { /* private window */ }
    });
  }

  // 2. The phone menu closes when a link in it is followed or Escape is pressed.
  var menu = document.querySelector(".menu");
  if (menu) {
    menu.addEventListener("click", function (e) { if (e.target.closest("a")) menu.open = false; });
    document.addEventListener("keydown", function (e) {
      if (e.key === "Escape" && menu.open) { menu.open = false; menu.querySelector("summary").focus(); }
    });
    document.addEventListener("click", function (e) { if (menu.open && !menu.contains(e.target)) menu.open = false; });
  }

  // 3. Copy buttons.
  document.querySelectorAll("[data-copy]").forEach(function (btn) {
    var label = btn.textContent;
    btn.addEventListener("click", function () {
      var el = document.getElementById(btn.getAttribute("data-copy"));
      if (!el) return;
      var text = el.textContent.replace(/\s+#[^\n]*/g, "").trim();
      function done() {
        btn.textContent = btn.getAttribute("data-done") || label;
        btn.classList.add("done");
        setTimeout(function () { btn.textContent = label; btn.classList.remove("done"); }, 1600);
      }
      function select() {
        var r = document.createRange();
        r.selectNodeContents(el);
        var s = window.getSelection();
        s.removeAllRanges();
        s.addRange(r);
      }
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(done, select);
      } else {
        select();
      }
    });
  });

  // 3b. Documentation: "Copy for agent", "Copy prompt" and each section's copy button
  //     copy the Markdown kept in a <script type="text/markdown">; every code block in
  //     a page made from a README gets a copy button of its own.
  function copyText(text, btn) {
    var label = btn.querySelector("span") || btn;
    var was = label.textContent;
    function done() {
      label.textContent = btn.getAttribute("data-done") || "copied";
      btn.classList.add("done");
      setTimeout(function () { label.textContent = was; btn.classList.remove("done"); }, 1600);
    }
    function fallback() {
      var area = document.createElement("textarea");
      area.value = text;
      area.setAttribute("readonly", "");
      area.style.position = "fixed";
      area.style.opacity = "0";
      document.body.appendChild(area);
      area.select();
      try { if (document.execCommand("copy")) done(); } catch (e) { /* nothing more to try */ }
      document.body.removeChild(area);
    }
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(done, fallback);
    } else {
      fallback();
    }
  }
  document.querySelectorAll("[data-md]").forEach(function (btn) {
    btn.addEventListener("click", function () {
      var src = document.getElementById(btn.getAttribute("data-md"));
      if (src) copyText(src.textContent.replace(/<\\\//g, "</"), btn);
    });
  });
  document.querySelectorAll(".prose pre.code").forEach(function (pre) {
    if (pre.parentNode.classList.contains("code-copy")) return;
    var wrap = document.createElement("div");
    wrap.className = "code-copy";
    pre.parentNode.insertBefore(wrap, pre);
    wrap.appendChild(pre);
    var btn = document.createElement("button");
    btn.type = "button";
    btn.className = "copy";
    btn.setAttribute("data-done", "copied");
    btn.innerHTML = "<span>copy</span>";
    btn.addEventListener("click", function () { copyText(pre.textContent.replace(/\n$/, ""), btn); });
    wrap.appendChild(btn);
  });

  // The version menu closes on a click outside it or Escape.
  var ver = document.querySelector(".ver-menu");
  if (ver) {
    document.addEventListener("click", function (e) { if (ver.open && !ver.contains(e.target)) ver.open = false; });
    document.addEventListener("keydown", function (e) {
      if (e.key === "Escape" && ver.open) { ver.open = false; ver.querySelector("summary").focus(); }
    });
  }

  // The documentation menu starts folded on a phone.
  var side = document.querySelector(".side-menu");
  if (side && window.matchMedia("(max-width: 860px)").matches) side.open = false;

  // 4. Code tabs. Without JavaScript every sample is shown, one under another.
  document.querySelectorAll('[role="tablist"]').forEach(function (list) {
    var tabs = Array.prototype.slice.call(list.querySelectorAll('[role="tab"]'));
    function select(tab, focus) {
      tabs.forEach(function (t) {
        var on = t === tab;
        t.setAttribute("aria-selected", on ? "true" : "false");
        t.tabIndex = on ? 0 : -1;
        var panel = document.getElementById(t.getAttribute("aria-controls"));
        if (panel) panel.hidden = !on;
      });
      if (focus) tab.focus();
    }
    tabs.forEach(function (tab, i) {
      tab.addEventListener("click", function () { select(tab, false); });
      tab.addEventListener("keydown", function (e) {
        var step = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[e.key];
        if (!step) return;
        e.preventDefault();
        select(tabs[(i + step + tabs.length) % tabs.length], true);
      });
    });
    if (tabs.length) select(tabs[0], false);
  });

  // 5. The table of contents marks the section being read.
  var toc = document.querySelector(".toc");
  if (toc && "IntersectionObserver" in window) {
    var links = {};
    toc.querySelectorAll('a[href^="#"]').forEach(function (a) { links[a.getAttribute("href").slice(1)] = a; });
    var seen = new Set();
    var spy = new IntersectionObserver(function (entries) {
      entries.forEach(function (e) { if (e.isIntersecting) seen.add(e.target.id); else seen.delete(e.target.id); });
      var first = Object.keys(links).find(function (id) { return seen.has(id); });
      Object.keys(links).forEach(function (id) { links[id].classList.toggle("is-on", id === first); });
    }, { rootMargin: "-20% 0px -60% 0px" });
    Object.keys(links).forEach(function (id) { var el = document.getElementById(id); if (el) spy.observe(el); });
  }

  // 6. The drawings move only while they are on screen, and any of their buttons stops them all.
  if ("IntersectionObserver" in window) {
    var live = new IntersectionObserver(function (entries) {
      entries.forEach(function (e) { e.target.setAttribute("data-live", e.isIntersecting ? "1" : "0"); });
    });
    document.querySelectorAll(".ill-wrap").forEach(function (el) { live.observe(el); });
  }
  if (!window.matchMedia("(prefers-reduced-motion: reduce)").matches) {
    var stops = Array.prototype.map.call(document.querySelectorAll(".ill-wrap"), function (el) {
      var btn = document.createElement("button");
      btn.type = "button";
      btn.className = "ill-stop";
      btn.textContent = "Pause";
      btn.setAttribute("aria-label", "Pause the drawings");
      btn.addEventListener("click", function () {
        var off = document.documentElement.classList.toggle("no-motion");
        stops.forEach(function (b) {
          b.textContent = off ? "Play" : "Pause";
          b.setAttribute("aria-label", off ? "Play the drawings" : "Pause the drawings");
        });
      });
      el.appendChild(btn);
      return btn;
    });
  }

  // 7. The horse's mane is the event loop. Operations queue on its segments one by one;
  //    then a single io_uring_enter sends them all, and the next turn starts. The line in
  //    the hero counts along. It does so once each time the horse comes into view, and
  //    again when the pointer reaches it, and then rests lit. Without JavaScript, or for readers who ask for reduced
  //    motion, the mane is lit and the line says what a full turn does.
  var hero = document.getElementById("hero");
  var still = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  var steed = hero && hero.querySelector(".steed");
  if (!steed || still || !("IntersectionObserver" in window)) return;

  var segs = Array.prototype.slice.call(steed.querySelectorAll(".m"));
  var ops = hero.querySelector("[data-ops]");
  var sys = hero.querySelector("[data-sys]");
  var epoll = hero.querySelector("[data-epoll]");
  var timer = null;
  var busy = false;

  function later(fn, ms) { timer = setTimeout(fn, ms); }
  function show(queued, calls) {
    segs.forEach(function (m, i) { m.classList.toggle("on", i < queued); });
    ops.textContent = queued;
    sys.textContent = calls;
    epoll.textContent = queued;
  }
  function turn() {
    // Tasks run and queue their operations: nothing has entered the kernel yet.
    var k = 0;
    busy = true;
    steed.classList.remove("enter");
    show(0, 0);
    (function next() {
      if (k === segs.length) return later(enter, 420);
      k += 1;
      show(k, 0);
      later(next, 90 + Math.random() * 170);
    })();
  }
  function enter() {
    // One system call: everything is submitted, every completion comes back.
    sys.textContent = 1;
    steed.classList.add("enter");
    later(function () { steed.classList.remove("enter"); busy = false; }, 130);
  }
  steed.addEventListener("pointerenter", function () { if (!busy && steed.classList.contains("is-live")) turn(); });
  new IntersectionObserver(function (entries) {
    // Off screen it stops: an idle runtime should cost nothing.
    clearTimeout(timer);
    timer = null;
    busy = false;
    steed.classList.remove("enter");
    show(segs.length, 1);
    steed.classList.toggle("is-live", entries[0].isIntersecting);
    if (entries[0].isIntersecting) later(turn, 1600);
  }, { threshold: 0.15 }).observe(steed);
})();

/* A link to something folded, a milestone on the roadmap or an older release, opens it. */
(function () {
  function open() {
    var id = decodeURIComponent(location.hash.slice(1));
    var el = id && document.getElementById(id);
    if (!el || !el.closest) return;
    var d = el.closest("details");
    while (d) { d.open = true; d = d.parentElement && d.parentElement.closest("details"); }
    if (el.tagName === "DETAILS") el.scrollIntoView();
  }
  open();
  window.addEventListener("hashchange", open);
})();

/* The roadmap's track starts scrolled to where giong is now. */
(function () {
  "use strict";
  var here = document.querySelector('.journey [aria-current="step"]');
  var wrap = here && here.closest(".journey-wrap");
  if (wrap) wrap.scrollLeft = Math.max(0, here.offsetLeft - wrap.clientWidth * 0.6);
})();
