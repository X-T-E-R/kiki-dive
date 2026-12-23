/* Kiki Dive — Interactive Docs Search, ScrollSpy TOC, Drawer & Code Copy */
(function () {
  'use strict';

  document.addEventListener('DOMContentLoaded', function () {
    var isZh = (document.documentElement.lang || 'en').toLowerCase().indexOf('zh') === 0;
    var copyLabel = isZh ? '复制' : 'Copy';
    var copiedLabel = isZh ? '已复制' : 'Copied';

    // 1. Auto-wire copy buttons on every .docs-code-block
    document.querySelectorAll('.docs-code-block .copy-btn').forEach(function (btn) {
      btn.addEventListener('click', function () {
        var block = btn.closest('.docs-code-block');
        var pre = block && block.querySelector('pre');
        if (!pre) return;
        var text = pre.textContent.trim();
        var done = function () {
          btn.textContent = copiedLabel;
          btn.classList.add('is-copied');
          setTimeout(function () {
            btn.textContent = copyLabel;
            btn.classList.remove('is-copied');
          }, 1500);
        };
        if (navigator.clipboard && navigator.clipboard.writeText) {
          navigator.clipboard.writeText(text).then(done).catch(function () {
            fallbackCopy(text);
            done();
          });
        } else {
          fallbackCopy(text);
          done();
        }
      });
    });

    function fallbackCopy(text) {
      var ta = document.createElement('textarea');
      ta.value = text;
      ta.style.position = 'fixed';
      ta.style.opacity = '0';
      document.body.appendChild(ta);
      ta.select();
      try { document.execCommand('copy'); } catch (_) {}
      document.body.removeChild(ta);
    }

    // 2. Real-time Sidebar Keyword Filter
    var searchInput = document.getElementById('docs-search');
    var navGroups = Array.prototype.slice.call(document.querySelectorAll('.docs-nav-group'));
    var emptyMsg = document.getElementById('docs-search-empty');

    function applyFilter() {
      if (!searchInput) return;
      var q = searchInput.value.trim().toLowerCase();
      var totalVisible = 0;

      navGroups.forEach(function (group) {
        var links = Array.prototype.slice.call(group.querySelectorAll('a'));
        var groupVisible = 0;
        links.forEach(function (a) {
          var targetId = (a.getAttribute('href') || '').replace(/^#/, '');
          var sec = targetId ? document.getElementById(targetId) : null;
          var haystack = (a.textContent + ' ' + (a.getAttribute('data-keywords') || '') + ' ' + (sec ? sec.textContent.slice(0, 600) : '')).toLowerCase();
          var match = !q || haystack.indexOf(q) !== -1;
          a.parentElement.style.display = match ? '' : 'none';
          if (match) {
            groupVisible += 1;
            totalVisible += 1;
          }
        });
        group.style.display = groupVisible > 0 ? '' : 'none';
      });

      if (emptyMsg) {
        emptyMsg.classList.toggle('is-visible', totalVisible === 0);
      }
    }

    if (searchInput) {
      searchInput.addEventListener('input', applyFilter);
      window.addEventListener('keydown', function (ev) {
        if (ev.key === '/' && document.activeElement !== searchInput) {
          var tag = document.activeElement && document.activeElement.tagName;
          if (tag === 'INPUT' || tag === 'TEXTAREA') return;
          ev.preventDefault();
          searchInput.focus();
        }
      });
    }

    // 3. Mobile Drawer
    var sidebar = document.getElementById('docs-sidebar');
    var trigger = document.getElementById('docs-mobile-trigger');
    var closeBtn = document.getElementById('docs-drawer-close');
    var backdrop = document.getElementById('docs-backdrop');

    function setDrawer(open) {
      if (!sidebar) return;
      sidebar.classList.toggle('is-open', open);
      if (backdrop) backdrop.classList.toggle('is-open', open);
      if (trigger) trigger.setAttribute('aria-expanded', open ? 'true' : 'false');
    }

    if (trigger) trigger.addEventListener('click', function () { setDrawer(true); });
    if (closeBtn) closeBtn.addEventListener('click', function () { setDrawer(false); });
    if (backdrop) backdrop.addEventListener('click', function () { setDrawer(false); });
    if (sidebar) {
      sidebar.querySelectorAll('a').forEach(function (a) {
        a.addEventListener('click', function () { setDrawer(false); });
      });
    }
    window.addEventListener('keydown', function (ev) {
      if (ev.key === 'Escape') setDrawer(false);
    });

    // 4. ScrollSpy for Left Sidebar & Right TOC
    var sections = Array.prototype.slice.call(document.querySelectorAll('.docs-section[id]'));
    var sidebarLinks = Array.prototype.slice.call(document.querySelectorAll('.docs-nav-list a[href^="#"]'));
    var tocLinks = Array.prototype.slice.call(document.querySelectorAll('.docs-toc-list a[href^="#"]'));

    function setActive(id) {
      sidebarLinks.forEach(function (a) {
        a.classList.toggle('is-active', a.getAttribute('href') === '#' + id);
      });
      tocLinks.forEach(function (a) {
        a.classList.toggle('is-active', a.getAttribute('href') === '#' + id);
      });
    }

    if (sections.length > 0 && 'IntersectionObserver' in window) {
      var observer = new IntersectionObserver(function (entries) {
        entries.forEach(function (entry) {
          if (entry.isIntersecting) {
            setActive(entry.target.id);
          }
        });
      }, { rootMargin: '-90px 0px -65% 0px', threshold: 0 });

      sections.forEach(function (sec) { observer.observe(sec); });
    }

    if (window.location.hash) {
      setActive(window.location.hash.slice(1));
    } else if (sections[0]) {
      setActive(sections[0].id);
    }
  });
})();
