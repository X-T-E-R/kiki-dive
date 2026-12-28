(() => {
  const reducedMotionQuery = window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)");
  const isReducedMotion = reducedMotionQuery ? reducedMotionQuery.matches : false;

  const clamp = (v, lo, hi) => (v < lo ? lo : v > hi ? hi : v);
  const mix = (a, b, t) => a + (b - a) * t;
  const smoothstep = (e0, e1, x) => {
    const t = clamp((x - e0) / (e1 - e0), 0, 1);
    return t * t * (3 - 2 * t);
  };
  const bandFade = (p, inStart, inEnd, outStart, outEnd) => {
    if (p <= inStart || p >= outEnd) return 0;
    if (p < inEnd) return smoothstep(inStart, inEnd, p);
    if (p > outStart) return 1 - smoothstep(outStart, outEnd, p);
    return 1;
  };

  const els = {
    loader: document.getElementById("stage-loader"),
    header: document.getElementById("corner-header"),
    brandHome: document.getElementById("brand-home"),
    coverTitle: document.getElementById("cover-title"),
    scenes: [
      document.getElementById("scene-1"),
      document.getElementById("scene-2"),
      document.getElementById("scene-3"),
      document.getElementById("scene-4"),
      document.getElementById("scene-5"),
    ],
    copies: [
      document.getElementById("copy-1"),
      document.getElementById("copy-2"),
      document.getElementById("copy-3"),
      document.getElementById("copy-4"),
      document.getElementById("copy-5"),
    ],
    layers: {
      s1Scene: document.getElementById("s1-scene"),
      s1Mid: document.getElementById("s1-mid"),
      s1Near: document.getElementById("s1-near"),
      s2Scene: document.getElementById("s2-scene"),
      s2Mid: document.getElementById("s2-mid"),
      s2NearL: document.getElementById("s2-near-left"),
      s2NearR: document.getElementById("s2-near-right"),
      s3Scene: document.getElementById("s3-scene"),
      s3Mid: document.getElementById("s3-mid"),
      s3Near: document.getElementById("s3-near"),
      s4Scene: document.getElementById("s4-scene"),
      s4Mid: document.getElementById("s4-mid"),
      s4Near: document.getElementById("s4-near"),
      s5Scene: document.getElementById("s5-scene"),
      s5Mid: document.getElementById("s5-mid"),
      s5NearL: document.getElementById("s5-near-left"),
      s5NearR: document.getElementById("s5-near-right"),
      w1: document.getElementById("wipe-1"),
      w2L: document.getElementById("wipe-2-left"),
      w2R: document.getElementById("wipe-2-right"),
      w3: document.getElementById("wipe-3"),
      w4: document.getElementById("wipe-4"),
    },
    installDialog: document.getElementById("install-dialog"),
  };

  let pointerTargetX = 0;
  let pointerTargetY = 0;
  let pointerX = 0;
  let pointerY = 0;
  const isCoarsePointer = window.matchMedia && window.matchMedia("(pointer: coarse)").matches;
  const allowMotion = !isReducedMotion;
  const allowPointerParallax = allowMotion && !isCoarsePointer;

  const setSceneState = (sceneEl, visible, clipValue) => {
    sceneEl.style.visibility = visible ? "visible" : "hidden";
    sceneEl.style.clipPath = visible && clipValue ? clipValue : "none";
    if (!visible) {
      sceneEl.querySelectorAll(".layer-img").forEach((img) => {
        img.style.filter = "none";
        img.style.willChange = "auto";
      });
    }
  };

  const setLayerTransform = (el, txPct, tyPct, scaleVal = 1, blurPx = 0) => {
    const px = allowPointerParallax ? pointerX : 0;
    const py = allowPointerParallax ? pointerY : 0;
    const s = scaleVal === 1 ? "" : ` scale(${scaleVal.toFixed(4)})`;
    el.style.transform = `translate3d(${(txPct + px * el._pxGain).toFixed(3)}%, ${(tyPct + py * el._pyGain).toFixed(3)}%, 0)${s}`;
    el.style.willChange = allowMotion ? "transform" : "auto";
    if (allowMotion && blurPx > 0.15) {
      el.style.filter = `blur(${blurPx.toFixed(2)}px)`;
    } else {
      el.style.filter = "none";
    }
  };

  Object.values(els.layers).forEach((el) => {
    el._pxGain = 0;
    el._pyGain = 0;
  });
  els.layers.s1Scene._pxGain = 0.35; els.layers.s1Scene._pyGain = 0.25;
  els.layers.s1Mid._pxGain = 0.95;   els.layers.s1Mid._pyGain = 0.45;
  els.layers.s1Near._pxGain = -1.6;  els.layers.s1Near._pyGain = -0.8;
  els.layers.s2Scene._pxGain = 0.35; els.layers.s2Scene._pyGain = 0.25;
  els.layers.s2Mid._pxGain = 0.85;   els.layers.s2Mid._pyGain = 0.4;
  els.layers.s2NearL._pxGain = -1.4; els.layers.s2NearL._pyGain = -0.6;
  els.layers.s2NearR._pxGain = 1.4;  els.layers.s2NearR._pyGain = -0.6;
  els.layers.s3Scene._pxGain = 0.35; els.layers.s3Scene._pyGain = 0.25;
  els.layers.s3Mid._pxGain = 0.95;   els.layers.s3Mid._pyGain = 0.45;
  els.layers.s3Near._pxGain = -1.5;  els.layers.s3Near._pyGain = -0.7;
  els.layers.s4Scene._pxGain = 0.35; els.layers.s4Scene._pyGain = 0.25;
  els.layers.s4Mid._pxGain = 0.95;   els.layers.s4Mid._pyGain = 0.45;
  els.layers.s4Near._pxGain = -1.5;  els.layers.s4Near._pyGain = -0.7;
  els.layers.s5Scene._pxGain = 0.3;  els.layers.s5Scene._pyGain = 0.2;
  els.layers.s5Mid._pxGain = 0.85;   els.layers.s5Mid._pyGain = 0.4;
  els.layers.s5NearL._pxGain = -1.4; els.layers.s5NearL._pyGain = -0.6;
  els.layers.s5NearR._pxGain = 1.4;  els.layers.s5NearR._pyGain = -0.6;

  const setCopyOpacity = (copyEl, opacity) => {
    const cleanOp = opacity < 0.02 ? 0 : opacity;
    copyEl.style.opacity = cleanOp.toFixed(3);
    copyEl.style.visibility = cleanOp > 0 ? "visible" : "hidden";
    copyEl.classList.toggle("is-interactive", cleanOp > 0.45);
  };

  const renderAtProgress = (rawP) => {
    const p = clamp(rawP, 0, 1);

    // Corner chrome strictly hidden at p = 0; revealed cleanly once scrolling starts.
    const showChrome = isReducedMotion ? p >= 0.04 : p >= 0.035;
    if (showChrome) {
      const chromeOp = isReducedMotion ? 1 : smoothstep(0.035, 0.068, p);
      els.header.style.opacity = chromeOp.toFixed(3);
      els.header.style.visibility = "visible";
      els.header.classList.add("is-visible");
      els.header.removeAttribute("inert");
    } else {
      els.header.style.opacity = "0";
      els.header.style.visibility = "hidden";
      els.header.classList.remove("is-visible");
      els.header.setAttribute("inert", "");
    }

    // Scene 1: 0.00 .. 0.22 (completely occluded after 0.22)
    const s1Active = p < 0.22;
    setSceneState(els.scenes[0], s1Active, "none");
    if (s1Active) {
      const t1 = allowMotion ? clamp(p / 0.20, 0, 1) : 0;
      setLayerTransform(els.layers.s1Scene, mix(-1.2, 1.4, t1), mix(0.4, -1.2, t1), 1.05);
      setLayerTransform(els.layers.s1Mid, mix(0, -1.8, t1), mix(0, 3.2, t1), 1.0);
      setLayerTransform(els.layers.s1Near, mix(0, -9.5, t1), mix(0, -2.5, t1), 1.0, mix(0, 2.8, t1));

      const titleFade = p < 0.025 ? 1 : 1 - smoothstep(0.025, 0.068, p);
      const titleDrift = allowMotion ? smoothstep(0.015, 0.075, p) * -14 : 0;
      els.coverTitle.style.opacity = titleFade.toFixed(3);
      els.coverTitle.style.visibility = titleFade > 0.02 ? "visible" : "hidden";
      const pxShift = allowPointerParallax ? pointerX * 0.55 : 0;
      const pyShift = allowPointerParallax ? pointerY * 0.35 : 0;
      els.coverTitle.style.transform = `translate3d(calc(-50% + ${pxShift.toFixed(2)}%), calc(-100% + ${titleDrift.toFixed(2)}% + ${pyShift.toFixed(2)}%), 0)`;
    } else {
      els.coverTitle.style.opacity = "0";
      els.coverTitle.style.visibility = "hidden";
    }

    // Wipe 1 (Right -> Left architectural pier, solid X band 35.16% .. 64.82%)
    let s2Clip = "none";
    const s2Active = p >= 0.16 && p < 0.412;
    if (p >= 0.16 && p < 0.22) {
      const wt1 = smoothstep(0.16, 0.22, p);
      const tx1 = mix(68, -68, wt1);
      els.layers.w1.style.visibility = "visible";
      setLayerTransform(els.layers.w1, tx1, 0, 1.0);
      const seamLeft = clamp(50 + tx1, 0, 100);
      s2Clip = `inset(0 0 0 ${seamLeft.toFixed(3)}%)`;
    } else {
      els.layers.w1.style.visibility = "hidden";
    }

    // Scene 2: 0.16 .. 0.412 (hidden behind closed steel doors at p >= 0.412)
    setSceneState(els.scenes[1], s2Active, s2Clip);
    if (s2Active) {
      const t2 = allowMotion ? clamp((p - 0.20) / 0.20, 0, 1) : 0;
      setLayerTransform(els.layers.s2Scene, mix(-0.8, 0.8, t2), mix(0.6, -0.8, t2), 1.04);
      setLayerTransform(els.layers.s2Mid, 0, mix(1.4, -1.6, t2), 1.0);
      setLayerTransform(els.layers.s2NearL, mix(0, -10.5, t2), 0, 1.0);
      setLayerTransform(els.layers.s2NearR, mix(0, 10.5, t2), 0, 1.0);
    }

    // Wipe 2 (Symmetrical parting dark steel doors, 0.38 .. 0.44, shut 0.44..0.56)
    const w2Active = p >= 0.38 && p < 0.44;
    let swapBehindDoors = false;
    if (w2Active) {
      const wt2 = clamp((p - 0.38) / 0.06, 0, 1);
      let doorTravel;
      if (wt2 < 0.42) {
        doorTravel = mix(52, -1.2, smoothstep(0, 0.42, wt2));
      } else if (wt2 <= 0.58) {
        doorTravel = -1.2;
      } else {
        doorTravel = mix(-1.2, 52, smoothstep(0.58, 1.0, wt2));
      }
      swapBehindDoors = wt2 >= 0.50;
      els.layers.w2L.style.visibility = "visible";
      els.layers.w2R.style.visibility = "visible";
      setLayerTransform(els.layers.w2L, -doorTravel, 0, 1.0);
      setLayerTransform(els.layers.w2R, doorTravel, 0, 1.0);
    } else {
      els.layers.w2L.style.visibility = "hidden";
      els.layers.w2R.style.visibility = "hidden";
      swapBehindDoors = p >= 0.44;
    }

    // Scene 3: active cleanly after closed doors mid-swap (0.410 .. 0.66)
    const s3Active = (w2Active ? swapBehindDoors : p >= 0.44) && p < 0.66;
    setSceneState(els.scenes[2], s3Active, "none");
    if (s3Active) {
      const t3 = allowMotion ? clamp((p - 0.42) / 0.22, 0, 1) : 0;
      // Pan s3Scene slightly rightward within overscan so rear desk edge stays tucked behind s3Mid.
      setLayerTransform(els.layers.s3Scene, mix(2.2, 3.6, t3), mix(0.6, -1.0, t3), 1.08);
      setLayerTransform(els.layers.s3Mid, mix(-1.2, 1.0, t3), mix(1.4, -1.4, t3), 1.0);
      const blur3 = t3 < 0.35 ? mix(2.2, 0, t3 / 0.35) : 0;
      setLayerTransform(els.layers.s3Near, mix(-2.0, 9.5, t3), mix(-0.8, -2.0, t3), 1.0, blur3);
    }

    // Wipe 3 (Horizontal walnut desk ledge Bottom -> Top, solid Y band 39.86% .. 69.12%)
    let s4Clip = "none";
    const s4Active = p >= 0.60 && p < 0.88;
    if (p >= 0.60 && p < 0.66) {
      const wt3 = smoothstep(0.60, 0.66, p);
      const ty3 = mix(62, -71, wt3);
      els.layers.w3.style.visibility = "visible";
      setLayerTransform(els.layers.w3, 0, ty3, 1.0);
      const seamTop = clamp(54.49 + ty3, 0, 100);
      s4Clip = `inset(${seamTop.toFixed(3)}% 0 0 0)`;
    } else {
      els.layers.w3.style.visibility = "hidden";
    }

    // Scene 4: 0.60 .. 0.88
    setSceneState(els.scenes[3], s4Active, s4Clip);
    if (s4Active) {
      const t4 = allowMotion ? clamp((p - 0.64) / 0.22, 0, 1) : 0;
      setLayerTransform(els.layers.s4Scene, mix(1.0, -1.2, t4), mix(0.4, -1.2, t4), 1.05);
      setLayerTransform(els.layers.s4Mid, mix(0, 2.0, t4), mix(1.2, -1.6, t4), 1.0);
      setLayerTransform(els.layers.s4Near, mix(0, -8.5, t4), mix(0, -2.0, t4), 1.0);
    }

    // Wipe 4 (Left -> Right limestone & steel mullion, solid X band 33.39% .. 66.59%)
    let s5Clip = "none";
    const s5Active = p >= 0.82;
    if (p >= 0.82 && p < 0.88) {
      const wt4 = smoothstep(0.82, 0.88, p);
      const tx4 = mix(-68, 68, wt4);
      els.layers.w4.style.visibility = "visible";
      setLayerTransform(els.layers.w4, tx4, 0, 1.0);
      const seamRight = clamp(100 - (50 + tx4), 0, 100);
      s5Clip = `inset(0 ${seamRight.toFixed(3)}% 0 0)`;
    } else {
      els.layers.w4.style.visibility = "hidden";
    }

    // Scene 5: 0.82 .. 1.00
    setSceneState(els.scenes[4], s5Active, s5Clip);
    if (s5Active) {
      const t5 = allowMotion ? clamp((p - 0.86) / 0.14, 0, 1) : 0;
      setLayerTransform(els.layers.s5Scene, mix(-0.8, 0.8, t5), mix(0.8, -0.8, t5), 1.04);
      setLayerTransform(els.layers.s5Mid, 0, mix(1.5, -1.2, t5), 1.0);
      setLayerTransform(els.layers.s5NearL, mix(0, -9.0, t5), mix(0, 3.0, t5), 1.0);
      setLayerTransform(els.layers.s5NearR, mix(0, 9.0, t5), mix(0, 3.0, t5), 1.0);
    }

    // Header dark/light tone matches visible scene corners
    const inDarkScene = (p >= 0.21 && p < 0.41) || (p >= 0.645 && p < 0.875);
    els.header.classList.toggle("is-dark-scene", inDarkScene);
    els.header.classList.toggle("is-light-scene", !inDarkScene);

    // Chapter copy beats
    setCopyOpacity(els.copies[0], bandFade(p, 0.055, 0.075, 0.145, 0.162));
    setCopyOpacity(els.copies[1], bandFade(p, 0.215, 0.240, 0.365, 0.382));
    setCopyOpacity(els.copies[2], bandFade(p, 0.435, 0.460, 0.585, 0.602));
    setCopyOpacity(els.copies[3], bandFade(p, 0.655, 0.680, 0.805, 0.822));
    setCopyOpacity(els.copies[4], p >= 0.875 ? smoothstep(0.875, 0.905, p) : 0);
  };

  const getScrollProgress = () => {
    const maxScroll = Math.max(1, document.documentElement.scrollHeight - window.innerHeight);
    return clamp(window.scrollY / maxScroll, 0, 1);
  };

  let targetP = getScrollProgress();
  let currentP = targetP;
  let rafId = null;

  const tick = () => {
    if (isReducedMotion) {
      currentP = getScrollProgress();
      pointerX = 0;
      pointerY = 0;
      renderAtProgress(currentP);
      rafId = null;
      return;
    }

    const dp = targetP - currentP;
    const dpx = pointerTargetX - pointerX;
    const dpy = pointerTargetY - pointerY;
    if (Math.abs(dp) < 0.0002 && Math.abs(dpx) < 0.001 && Math.abs(dpy) < 0.001) {
      currentP = targetP;
      pointerX = pointerTargetX;
      pointerY = pointerTargetY;
      renderAtProgress(currentP);
      rafId = null;
      return;
    }

    currentP += dp * 0.16;
    pointerX += dpx * 0.12;
    pointerY += dpy * 0.12;
    renderAtProgress(currentP);
    rafId = window.requestAnimationFrame(tick);
  };

  const requestTick = () => {
    if (rafId === null) rafId = window.requestAnimationFrame(tick);
  };

  window.addEventListener("scroll", () => {
    targetP = getScrollProgress();
    requestTick();
  }, { passive: true });

  window.addEventListener("resize", () => {
    targetP = getScrollProgress();
    requestTick();
  }, { passive: true });

  if (allowPointerParallax) {
    window.addEventListener("pointermove", (ev) => {
      if (ev.pointerType !== "mouse") return;
      pointerTargetX = (ev.clientX / Math.max(1, window.innerWidth) - 0.5) * 2;
      pointerTargetY = (ev.clientY / Math.max(1, window.innerHeight) - 0.5) * 2;
      requestTick();
    }, { passive: true });
  }

  els.brandHome.addEventListener("click", () => {
    window.scrollTo({ top: 0, behavior: allowMotion ? "smooth" : "auto" });
  });

  // Install <dialog> modal
  const setOsTab = (osKey) => {
    els.installDialog.querySelectorAll("[data-os]").forEach((btn) => {
      const match = btn.getAttribute("data-os") === osKey;
      btn.classList.toggle("is-active", match);
      btn.setAttribute("aria-selected", String(match));
    });
    els.installDialog.querySelectorAll("[data-os-panel]").forEach((panel) => {
      const match = panel.getAttribute("data-os-panel") === osKey;
      panel.classList.toggle("is-active", match);
      panel.hidden = !match;
    });
  };

  const detectDefaultOs = () => {
    const ua = navigator.userAgent.toLowerCase();
    if (ua.includes("mac")) return "macos";
    if (ua.includes("linux")) return "linux";
    return "windows";
  };

  document.querySelectorAll("[data-open-install]").forEach((btn) => {
    btn.addEventListener("click", () => {
      setOsTab(detectDefaultOs());
      if (!els.installDialog.open) els.installDialog.showModal();
    });
  });

  els.installDialog.querySelectorAll("[data-os]").forEach((btn) => {
    btn.addEventListener("click", () => setOsTab(btn.getAttribute("data-os")));
  });

  document.querySelectorAll("[data-close-dialog]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const dlg = document.getElementById(btn.getAttribute("data-close-dialog"));
      if (dlg && dlg.open) dlg.close();
    });
  });

  if (els.installDialog) {
    els.installDialog.addEventListener("click", (ev) => {
      if (ev.target === els.installDialog) els.installDialog.close();
    });
  }

  document.querySelectorAll("[data-copy-target]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const target = document.getElementById(btn.getAttribute("data-copy-target"));
      if (!target) return;
      const text = target.textContent.trim();
      const markCopied = () => {
        btn.textContent = "Copied";
        btn.setAttribute("data-copied", "true");
        window.setTimeout(() => {
          btn.textContent = "Copy";
          btn.removeAttribute("data-copied");
        }, 1600);
      };
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(markCopied).catch(markCopied);
      } else {
        markCopied();
      }
    });
  });

  // Boot & readiness synchronization
  renderAtProgress(currentP);

  const waitImgReady = (img) => new Promise((resolve) => {
    if (img.complete && img.naturalWidth > 0) {
      resolve();
      return;
    }
    const done = () => resolve();
    img.addEventListener("load", done, { once: true });
    img.addEventListener("error", done, { once: true });
    window.setTimeout(done, 10000);
  });

  const warmDecodeRemaining = () => {
    const imgs = Array.from(document.querySelectorAll("img.layer-img"));
    const queue = () => {
      for (const img of imgs) {
        if (typeof img.decode === "function") img.decode().catch(() => {});
      }
    };
    if (typeof window.requestIdleCallback === "function") {
      window.requestIdleCallback(queue, { timeout: 1500 });
    } else {
      window.setTimeout(queue, 300);
    }
  };

  const isImgCurrentlyVisible = (img) => {
    const cs = window.getComputedStyle(img);
    if (cs.visibility === "hidden" || cs.display === "none") return false;
    const parentScene = img.closest(".scene-layer");
    if (parentScene && window.getComputedStyle(parentScene).visibility === "hidden") return false;
    return true;
  };

  const boot = async () => {
    const priorityImgs = Array.from(document.querySelectorAll("img.layer-img")).filter(isImgCurrentlyVisible);
    await Promise.all([
      ...priorityImgs.map(waitImgReady),
      document.fonts ? document.fonts.ready.catch(() => {}) : Promise.resolve(),
    ]);

    els.loader.classList.add("is-ready");
    renderAtProgress(currentP);
    warmDecodeRemaining();
  };

  boot();
})();
