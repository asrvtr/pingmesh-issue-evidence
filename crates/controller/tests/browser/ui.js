// Browser checks for the web UI at phone widths. Run by tests/browser.rs: node ui.js BASE_URL
const { chromium } = require('playwright');
const fs = require('fs');
const base = process.argv[2];
const shots = process.env.PINGMESH_SHOT_DIR || '';
const PAGES = ['/', '/triage', '/triage?range=24h', '/probes', '/map', '/pair?src=ams&dst=fra'];
// Folded Surface Duo-style screen (540x720), a small phone and a normal one.
const VIEWPORTS = [
  { name: 'duo-folded', width: 540, height: 720 },
  { name: 'phone-small', width: 360, height: 640 },
  { name: 'phone', width: 390, height: 844 },
];
const failures = [];
const check = (ok, msg) => { if (!ok) failures.push(msg); };
const slug = (p) => (p === '/' ? 'matrix' : p.replace(/[^a-z0-9]+/gi, '_').replace(/^_|_$/g, ''));

const utcSecond = (secs) => new Date(secs * 1000).toISOString().slice(0, 19).replace('T', ' ') + ' UTC';
const apiPair = async (page, url) => page.evaluate(async (u) => (await fetch(u)).json(), url);
async function openGraph(page, path, hash) {
  await page.goto(base + path + hash, { waitUntil: 'load' });
  await page.locator('.graph-viewer:target').waitFor();
  await page.locator('.graph-viewer:target .chart-large svg').waitFor();
  await page.waitForTimeout(120);
}
async function hoverIndex(page, idx, yFraction = 0.5) {
  const pt = await page.evaluate(({ idx, yFraction }) => {
    const svg = document.querySelector('.graph-viewer:target .chart-large svg');
    const left = Number(svg.dataset.plotLeft), right = Number(svg.dataset.plotRight);
    const top = Number(svg.dataset.plotTop), bottom = Number(svg.dataset.plotBottom);
    const n = Number(svg.dataset.windows);
    const p = svg.createSVGPoint();
    p.x = left + (idx + 0.5) * (right - left) / n;
    p.y = top + (bottom - top) * yFraction;
    const s = p.matrixTransform(svg.getScreenCTM());
    return { x: s.x, y: s.y };
  }, { idx, yFraction });
  await page.mouse.move(pt.x, pt.y);
  return pt;
}
async function waitTooltip(page, ts) {
  await page.waitForFunction((ts) => {
    const t = document.querySelector('.chart-tip');
    return t && !t.hidden && t.dataset.windowStart === String(ts) && t.dataset.state !== 'loading';
  }, ts, { timeout: 5000 });
  return await page.evaluate(() => {
    const t = document.querySelector('.chart-tip');
    const rect = t.getBoundingClientRect();
    const rows = {};
    for (const div of t.querySelectorAll('dl > div')) {
      const dt = div.querySelector('dt')?.textContent || '';
      const dd = div.querySelector('dd')?.textContent || '';
      rows[dt] = dd;
    }
    const attrsTip = {};
    for (const dd of t.querySelectorAll('dd[data-tip]')) attrsTip[dd.dataset.tip] = dd.textContent;
    return {
      state: t.dataset.state,
      ws: t.dataset.windowStart,
      text: t.innerText,
      stateText: t.querySelector('.tip-state')?.textContent || '',
      time: t.querySelector('.tip-time time')?.textContent || '',
      rows,
      attrsTip,
      rect: { left: rect.left, top: rect.top, right: rect.right, bottom: rect.bottom },
    };
  });
}
const visibleTickCounts = (dialog) => dialog.evaluate((el) => {
  const svg = el.querySelector('.chart-large svg');
  const vis = (sel) => [...svg.querySelectorAll(sel)].filter((n) => getComputedStyle(n).display !== 'none' && n.getBoundingClientRect().width > 0);
  return { xs: vis('text.time').map((n) => n.textContent), ys: vis('text.y').map((n) => n.textContent) };
});

(async () => {
  const browser = await chromium.launch({ args: ['--no-proxy-server'] });
  if (shots) fs.mkdirSync(shots, { recursive: true });
  for (const vp of VIEWPORTS) {
    const ctx = await browser.newContext({ viewport: { width: vp.width, height: vp.height }, deviceScaleFactor: 2, hasTouch: true, isMobile: true });
    const page = await ctx.newPage();
    page.on('pageerror', (error) => check(false, `${vp.name}: browser script error: ${error.message}`));
    for (const path of PAGES) {
      await page.goto(base + path, { waitUntil: 'load' });
      if (shots) await page.screenshot({ path: `${shots}/${vp.name}-${slug(path)}.png`, fullPage: false });
      const m = await page.evaluate((vw) => {
        const banner = document.querySelector('footer.version-banner#version-banner');
        const bannerStyle = banner ? getComputedStyle(banner) : null;
        const bannerBox = banner ? banner.getBoundingClientRect() : null;
        const wide = [];
        for (const el of document.querySelectorAll('body *')) {
          const r = el.getBoundingClientRect();
          if (r.width === 0 || r.height === 0) continue;
          if (r.right > vw + 1) {
            // Fine when an ancestor scrolls sideways by design.
            let p = el.parentElement, scrolls = false;
            while (p && p !== document.body) {
              const o = getComputedStyle(p).overflowX;
              if (o === 'auto' || o === 'scroll') { scrolls = true; break; }
              p = p.parentElement;
            }
            if (!scrolls) wide.push(el.tagName + '.' + (el.className || '') + ' right=' + Math.round(r.right));
          }
        }
        const small = [];
        for (const el of document.querySelectorAll('header a, header button, main button, main a.step, .seg a')) {
          const r = el.getBoundingClientRect();
          if (r.width && r.height && r.height < 36) small.push(el.textContent.trim().slice(0, 20) + ' h=' + Math.round(r.height));
        }
        return {
          overflow: document.documentElement.scrollWidth - vw,
          wide: wide.slice(0, 5),
          small: small.slice(0, 5),
          viewportMeta: !!document.querySelector('meta[name=viewport]'),
          icons: document.querySelectorAll('table.mx .cell .ico').length,
          cellText: [...document.querySelectorAll('table.mx td.cell')].map((c) => c.textContent).join(' '),
          layoutWidth: window.innerWidth,
          banner: banner ? {
            text: banner.textContent,
            color: bannerStyle.color,
            position: bannerStyle.position,
            bottom: bannerBox.bottom,
            top: bannerBox.top,
            right: bannerBox.right,
            left: bannerBox.left,
          } : null,
        };
      }, vp.width);
      const where = `${vp.name} ${path}`;
      check(m.viewportMeta, `${where}: no viewport meta`);
      check(m.layoutWidth <= vp.width + 1, `${where}: the layout viewport grew to ${m.layoutWidth}px (something is wider than the screen)`);
      check(m.overflow <= 1, `${where}: the page scrolls sideways by ${m.overflow}px: ${m.wide.join('; ')}`);
      check(m.small.length === 0, `${where}: tap targets under 36px: ${m.small.join('; ')}`);
      check(!!m.banner, `${where}: no version banner`);
      if (m.banner) {
        check(/Pingmesh\s+\d+\.\d+\.\d+/.test(m.banner.text), `${where}: banner lacks the version: ${m.banner.text}`);
        check(m.banner.color === 'rgb(255, 255, 255)', `${where}: banner text is not white: ${m.banner.color}`);
        check(m.banner.position === 'fixed', `${where}: banner is not fixed to the screen: ${m.banner.position}`);
        check(m.banner.bottom <= vp.height + 1 && m.banner.bottom >= vp.height - 2, `${where}: banner is not at the bottom: bottom=${m.banner.bottom} viewport=${vp.height}`);
        check(m.banner.left >= -1 && m.banner.right <= vp.width + 1, `${where}: banner overflows the viewport: ${m.banner.left}..${m.banner.right}`);
      }
      if (path === '/triage?range=24h') {
        // The day range's Episodes: the title, the times and the explanation must not sit on top
        // of one another, the explanation must read as prose, and the chip must stay chip-sized.
        const d = await page.evaluate(() => {
          const box = (el) => { const r = el.getBoundingClientRect(); return { l: r.left, r: r.right, t: r.top, b: r.bottom, w: r.width, h: r.height }; };
          const hit = (a, b) => a.l < b.r - 1 && b.l < a.r - 1 && a.t < b.b - 1 && b.t < a.b - 1;
          const out = { episodes: 0, overlaps: [], narrow: [], chips: [], titles: [] };
          for (const s of document.querySelectorAll('.epi > summary')) {
            out.episodes++;
            const parts = ['.chips', 'h3', '.since', '.meta', '.how', '.strip'].map((q) => [q, s.querySelector(':scope > ' + q)]).filter((x) => x[1]).map(([q, el]) => [q, box(el)]);
            for (let i = 0; i < parts.length; i++) for (let j = i + 1; j < parts.length; j++) if (hit(parts[i][1], parts[j][1])) out.overlaps.push(parts[i][0] + ' over ' + parts[j][0]);
            const how = s.querySelector(':scope > .how'), chips = [...s.querySelectorAll(':scope > .chips > .chip')], h3 = s.querySelector(':scope > h3');
            const lineH = parseFloat(getComputedStyle(how).lineHeight) || 20;
            if (box(how).w < 200) out.narrow.push(Math.round(box(how).w));
            if (!chips.length) out.chips.push(0);
            for (const chip of chips) if (box(chip).w > 180) out.chips.push(Math.round(box(chip).w));
            out.titles.push({ text: h3.textContent.trim(), lines: Math.round(box(h3).h / (parseFloat(getComputedStyle(h3).lineHeight) || 23)), lineH });
          }
          return out;
        }, vp.width);
        check(d.episodes > 0, `${where}: the day range lists no Episode, so its layout is not exercised`);
        check(d.overlaps.length === 0, `${where}: parts of an Episode sit on top of each other: ${d.overlaps.join('; ')}`);
        check(d.narrow.length === 0, `${where}: an Episode's explanation is squeezed to ${d.narrow.join(', ')}px`);
        check(d.chips.length === 0, `${where}: a severity chip is ${d.chips.join(', ')}px wide`);
        if (vp.width >= 500) check(d.titles.every((t) => t.lines === 1), `${where}: an Episode title wraps: ${JSON.stringify(d.titles.filter((t) => t.lines !== 1))}`);
      }
      if (path === '/') {
        const sl = await page.evaluate(() => { const e = document.querySelector('.scroll'); e.scrollLeft = 200; return [e.scrollWidth > e.clientWidth, e.scrollLeft]; });
        check(sl[0] && sl[1] > 0, `${where}: the Matrix does not scroll sideways (${sl})`);
        check(m.icons === 0, `${where}: Matrix cells still carry icons`);
        check(!/[!\u2713\u203c\u2715?\u2205\u2013]/.test(m.cellText.replace(/\s/g, '')), `${where}: punctuation in Matrix cells: ${m.cellText.slice(0, 80)}`);
      }
      if (path.startsWith('/pair')) {
        const dlg = await page.evaluate(() => {
          const dialog = document.querySelector('.pair-dialog');
          const box = dialog?.querySelector('.pair-box');
          const rect = (el) => { const r = el.getBoundingClientRect(); return { l: r.left, t: r.top, r: r.right, b: r.bottom, w: r.width, h: r.height }; };
          const tabs = [...(dialog?.querySelectorAll('[role=tab]') ?? [])];
          const summary = document.querySelector('#panel-summary');
          return {
            role: dialog?.getAttribute('role'),
            modal: dialog?.getAttribute('aria-modal'),
            labelled: !!document.getElementById(dialog?.getAttribute('aria-labelledby') || ''),
            box: box ? rect(box) : null,
            tabs: tabs.map((t) => ({ name: t.textContent.trim(), selected: t.getAttribute('aria-selected'), r: rect(t) })),
            summary: summary ? { hidden: summary.hidden, overflowY: getComputedStyle(summary).overflowY } : null,
            vw: innerWidth, vh: innerHeight,
          };
        });
        check(dlg.role === 'dialog' && dlg.modal === 'true' && dlg.labelled, `${where}: Pair dialog lacks dialog semantics or a name`);
        check(dlg.tabs.map((t) => t.name).join('|') === 'Summary Health|Graphs|History|Reverse Pair|Traces', `${where}: Pair tabs: ${dlg.tabs.map((t) => t.name)}`);
        check(dlg.tabs[0]?.selected === 'true', `${where}: Summary Health is not the initial tab`);
        check(dlg.box && dlg.box.l >= -1 && dlg.box.t >= -1 && dlg.box.r <= dlg.vw + 1 && dlg.box.b <= dlg.vh + 1, `${where}: Pair dialog is outside the viewport ${JSON.stringify(dlg.box)}`);
        check(dlg.tabs.every((t) => t.r.l >= -1 && t.r.r <= dlg.vw + 1 && t.r.t >= -1 && t.r.b <= dlg.vh + 1), `${where}: a Pair tab is not reachable without scrolling ${JSON.stringify(dlg.tabs)}`);
        check(dlg.tabs.every((t) => t.r.h >= 36), `${where}: a Pair tab is under 36px ${JSON.stringify(dlg.tabs.map((t) => t.r.h))}`);
        check(dlg.summary && dlg.summary.hidden === false && dlg.summary.overflowY === 'auto', `${where}: Summary Health is not the active contained panel`);
      }
    }
    // Triage: the left column must not stay stuck (it floated over the page while scrolling).
    await page.goto(base + '/triage', { waitUntil: 'load' });
    const pos = await page.evaluate(() => getComputedStyle(document.querySelector('.tri-left')).position);
    check(pos !== 'sticky', `${vp.name} /triage: the left column is ${pos} on a phone`);
    const tops = await page.evaluate(async () => {
      const el = document.querySelector('.tri-left');
      const before = el.getBoundingClientRect().top;
      window.scrollTo(0, 300);
      await new Promise((r) => setTimeout(r, 100));
      return [before, el.getBoundingClientRect().top, window.scrollY];
    });
    check(tops[2] === 0 || tops[1] < tops[0], `${vp.name} /triage: the page does not scroll the left column away (${tops})`);
    // Trace viewer: opens full screen, monospace, strict mtr text, X closes it.
    // The deep link selects the Traces category, so its links are usable directly.
    await page.goto(base + '/pair?src=ams&dst=fra#traces', { waitUntil: 'load' });
    await page.waitForTimeout(50);
    const deep = await page.evaluate(() => ({
      selected: document.querySelector('.pair-tabs [role=tab][aria-selected=true]')?.textContent.trim(),
      visible: !document.querySelector('#panel-traces')?.hidden,
    }));
    check(deep.selected === 'Traces' && deep.visible, `${vp.name}: #traces deep link did not select Traces ${JSON.stringify(deep)}`);
    const first = page.locator('a.trace-open').first();
    check(await first.isVisible(), `${vp.name}: the trace link is not visible in the Traces tab`);
    check((await first.count()) > 0, `${vp.name}: no trace to open`);
    if ((await first.count()) > 0) try {
      page.setDefaultTimeout(4000);
      await first.click();
      const v = page.locator('.viewer:target');
      check(await v.isVisible(), `${vp.name}: the viewer did not open`);
      const box = await v.boundingBox();
      check(box && box.width >= vp.width - 1 && box.height >= vp.height - 1, `${vp.name}: the viewer is not full screen ${JSON.stringify(box)}`);
      const info = await page.evaluate(() => {
        const pre = document.querySelector('.viewer:target pre.mtr.ip');
        const x = document.querySelector('.viewer:target .viewer-close').getBoundingClientRect();
        return { font: getComputedStyle(pre).fontFamily, text: pre.textContent, closeW: x.width, closeH: x.height };
      });
      check(/mono|Menlo|Consolas|Courier/i.test(info.font), `${vp.name}: viewer font is ${info.font}`);
      check(/^Start: /.test(info.text) && /HOST: /.test(info.text) && /1\.\|-- /.test(info.text), `${vp.name}: not mtr --report text: ${info.text.slice(0, 80)}`);
      check(info.closeW >= 44 && info.closeH >= 44, `${vp.name}: the close X is ${info.closeW}x${info.closeH}`);
      // Addresses by default; the toggle shows hostnames (fall back to the address where none).
      check(info.text.includes('198.51.100.7') && !info.text.includes('edge2.ams'), `${vp.name}: the default view is not addresses`);
      await page.locator('.viewer:target label[for^=host-]').click();
      const hostText = await page.locator('.viewer:target pre.mtr.host').innerText();
      check(await page.locator('.viewer:target pre.mtr.host').isVisible() && !(await page.locator('.viewer:target pre.mtr.ip').isVisible()), `${vp.name}: the hostname toggle did not switch the report`);
      check(hostText.includes('edge2.ams.example.net') && hostText.includes('fra-core1.example.net') && hostText.includes('10.0.0.1'), `${vp.name}: hostname view: ${hostText}`);
      check(!hostText.includes('198.51.100.7'), `${vp.name}: hostname view still shows an address that has a name`);
      if (shots) await page.screenshot({ path: `${shots}/${vp.name}-trace-viewer-hosts.png` });
      await page.locator('.viewer:target label[for^=ip-]').click();
      check(await page.locator('.viewer:target pre.mtr.ip').isVisible(), `${vp.name}: the IP toggle did not switch back`);
      if (shots) await page.screenshot({ path: `${shots}/${vp.name}-trace-viewer.png` });
      await page.locator('.viewer:target .viewer-close').click();
      check(!(await page.locator('.viewer:target').count()), `${vp.name}: the X did not close the viewer`);
      await first.click();
      const newestHash = await page.evaluate(() => location.hash);
      await page.locator('.viewer:target .viewer-close').focus();
      await page.keyboard.press('ArrowRight');
      check(await page.evaluate(() => location.hash) === newestHash, `${vp.name}: Right Arrow wrapped past the newest trace sample`);
      await page.keyboard.press('ArrowLeft');
      await page.waitForFunction((hash) => location.hash !== hash, newestHash);
      const olderHash = await page.evaluate(() => location.hash);
      check(await page.locator('.viewer:target').isVisible() && olderHash.startsWith('#trace-'), `${vp.name}: Left Arrow did not open the older trace sample`);
      check((await page.locator('.viewer:target .trace-step.newer[href]').getAttribute('href')) === newestHash, `${vp.name}: older trace did not keep its newer-series link`);
      await page.keyboard.press('ArrowLeft');
      await page.waitForTimeout(100);
      check(await page.evaluate(() => location.hash) === olderHash, `${vp.name}: Left Arrow wrapped past the oldest trace sample`);
      await page.keyboard.press('ArrowRight');
      await page.waitForFunction((hash) => location.hash === hash, newestHash);
      check(await page.locator('.viewer:target').isVisible(), `${vp.name}: Right Arrow did not return to the newer trace sample`);
      await page.locator('.viewer:target input.ip').focus();
      await page.keyboard.press('ArrowLeft');
      check(await page.evaluate(() => location.hash) === newestHash, `${vp.name}: ArrowLeft hijacked the trace hostname radio control`);
      await page.locator('.viewer:target .viewer-close').focus();
      await page.keyboard.press('Escape');
      check(!(await page.locator('.viewer:target').count()), `${vp.name}: Escape did not close the viewer`);
    } catch (e) { check(false, `${vp.name}: trace viewer: ${String(e.message).split('\n')[0]}`); }
    // Pair graph zoom: a larger dialog with the same range control, keyboard support and
    // several ways out. Exercise it at every phone width, not only in parsed HTML.
    await page.goto(base + '/pair?src=ams&dst=fra&range=24h', { waitUntil: 'load' });
    await page.locator('#tab-graphs').click();
    await page.waitForFunction(() => {
      const svg = document.querySelector('aside figure.chart svg');
      const scale = Math.abs(svg?.getScreenCTM()?.d || 0);
      return scale > 0 && [...svg.querySelectorAll('text')].every((n) => Math.abs(parseFloat(getComputedStyle(n).fontSize) * scale - 12) < 0.1);
    });
    const compact = await page.locator('aside figure.chart').first().evaluate((fig) => {
      const svg = fig.querySelector('svg');
      const scale = Math.abs(svg.getScreenCTM().d);
      return {
        widthRatio: svg.getBoundingClientRect().width / fig.getBoundingClientRect().width,
        fontSizes: [...svg.querySelectorAll('text')].map((n) => parseFloat(getComputedStyle(n).fontSize) * scale),
      };
    });
    check(Math.abs(compact.widthRatio - 0.5) < 0.02, `${vp.name}: compact graph is not half container width (${compact.widthRatio})`);
    check(compact.fontSizes.every((size) => Math.abs(size - 12) < 0.1), `${vp.name}: compact axis text is not stable at 12 CSS px (${compact.fontSizes.join(',')})`);
    const zoom = page.locator('a.chart-zoom').first();
    check((await page.locator('a.chart-zoom').count()) >= 2, `${vp.name}: not every Pair graph has a zoom icon`);
    if ((await zoom.count()) > 0) try {
      page.setDefaultTimeout(6000);
      const small = await page.locator('aside figure.chart svg').first().boundingBox();
      await zoom.click();
      let dialog = page.locator('.graph-viewer:target');
      check(await dialog.isVisible(), `${vp.name}: graph zoom did not open its dialog`);
      check(page.url().includes('range=24h') && page.url().includes('#graph-forward-tcp'), `${vp.name}: zoom URL does not preserve range and graph: ${page.url()}`);
      await page.waitForTimeout(120);
      check(await page.locator('.graph-viewer:target .graph-close').evaluate((el) => el === document.activeElement), `${vp.name}: opening zoom did not focus its close control`);
      const large = await dialog.locator('.chart-large svg').boundingBox();
      check(small && large && large.width > small.width, `${vp.name}: enlarged graph is not wider (${small?.width} -> ${large?.width})`);
      if (shots) await page.screenshot({ path: `${shots}/${vp.name}-pair-graph-zoom-24h.png`, fullPage: false });
      const closeBox = await page.locator('.graph-viewer:target .graph-close').boundingBox();
      check(closeBox && closeBox.width >= 44 && closeBox.height >= 44, `${vp.name}: graph close target is under 44px`);
      // Adaptive visible ticks: dense enough, never colliding, inside the SVG.
      const axes = await dialog.evaluate((el) => {
        const svg = el.querySelector('.chart-large svg');
        const vis = (sel) => [...svg.querySelectorAll(sel)].filter((n) => getComputedStyle(n).display !== 'none' && n.getBoundingClientRect().width > 0);
        const overlap = (nodes) => {
          const boxes = nodes.map((n) => n.getBoundingClientRect());
          for (let i = 0; i < boxes.length; i++) for (let j = i + 1; j < boxes.length; j++) {
            if (boxes[i].left < boxes[j].right && boxes[j].left < boxes[i].right && boxes[i].top < boxes[j].bottom && boxes[j].top < boxes[i].bottom) return true;
          }
          return false;
        };
        const xs = vis('text.time'), ys = vis('text.y');
        const srect = svg.getBoundingClientRect();
        const out = [...xs, ...ys].some((n) => {
          const r = n.getBoundingClientRect();
          return r.left < srect.left - 1 || r.right > srect.right + 1 || r.top < srect.top - 1 || r.bottom > srect.bottom + 1;
        });
        return {
          xcount: xs.length, ycount: ys.length, xoverlap: overlap(xs), yoverlap: overlap(ys), out,
          width: srect.width, modalWidth: el.querySelector('.graph-modal').getBoundingClientRect().width,
          caption: parseFloat(getComputedStyle(el.querySelector('.chart-large .graph-caption b')).fontSize),
          axisSize: parseFloat(getComputedStyle(svg.querySelector('text')).fontSize) * Math.abs(svg.getScreenCTM().d),
          unitLegend: (el.querySelector('.chart-large .chart-legend')?.textContent || '').includes('Y axis in ms'),
          p50: getComputedStyle(svg.querySelector('path.p50')).strokeWidth,
          p50ve: getComputedStyle(svg.querySelector('path.p50')).vectorEffect,
          grid: parseFloat(getComputedStyle(svg.querySelector('line.grid')).strokeWidth),
          baseline: parseFloat(getComputedStyle(svg.querySelector('line.baseline')).strokeWidth),
          baselineDash: getComputedStyle(svg.querySelector('line.baseline')).strokeDasharray,
        };
      });
      check(axes.xcount >= 2 && axes.xcount <= 10, `${vp.name}: visible 24h X ticks = ${axes.xcount}`);
      check(axes.ycount >= 4 && axes.ycount <= 7, `${vp.name}: visible 24h Y ticks = ${axes.ycount}`);
      check(!axes.xoverlap && !axes.yoverlap, `${vp.name}: axis labels overlap at ${vp.name}`);
      check(!axes.out, `${vp.name}: an axis label escapes the SVG`);
      check(axes.modalWidth <= vp.width + 1, `${vp.name}: enlarged modal is wider than the viewport`);
      check(Math.abs(axes.axisSize - axes.caption) <= 1, `${vp.name}: zoomed SVG text does not match caption size: ${JSON.stringify(axes)}`);
      check(axes.unitLegend, `${vp.name}: enlarged legend lacks the ms unit`);
      check(axes.p50 === '3px' && axes.p50ve === 'non-scaling-stroke', `${vp.name}: p50 stroke is not 3 CSS px / non-scaling: ${JSON.stringify(axes)}`);
      check(axes.grid <= 1.5 && axes.baseline <= 2 && axes.baselineDash !== 'none', `${vp.name}: grid/Baseline stroke weights: ${JSON.stringify(axes)}`);
      check((await dialog.locator('.graph-viewer-bar h3').innerText()).includes('ams') && (await dialog.locator('.graph-viewer-bar h3').innerText()).includes('fra'), `${vp.name}: modal title does not name the Pair`);
      for (let i = 0; i < 5; i++) {
        await page.keyboard.press('Tab');
        check(await page.evaluate(() => !!document.querySelector('.graph-viewer:target')?.contains(document.activeElement)), `${vp.name}: Tab escaped the graph dialog`);
      }
      await page.keyboard.press('Shift+Tab');
      check(await page.evaluate(() => !!document.querySelector('.graph-viewer:target')?.contains(document.activeElement)), `${vp.name}: Shift+Tab escaped the graph dialog`);
      await Promise.all([
        page.waitForNavigation({ waitUntil: 'load' }),
        dialog.locator('nav[aria-label="Enlarged graph history range"] a').first().click(),
      ]);
      dialog = page.locator('.graph-viewer:target');
      await dialog.locator('.chart-large svg').waitFor();
      await page.waitForTimeout(100);
      check(await dialog.isVisible(), `${vp.name}: changing range closed the enlarged graph`);
      check(page.url().includes('range=2h') && page.url().includes('#graph-forward-tcp'), `${vp.name}: in-modal range change lost graph state: ${page.url()}`);
      check((await dialog.locator('nav[aria-label="Enlarged graph history range"] a[aria-current]').innerText()) === '2h', `${vp.name}: in-modal 2h control is not current`);
      check(await page.evaluate(() => !!document.activeElement?.closest('nav[aria-label="Enlarged graph history range"]')), `${vp.name}: range change did not keep focus on the range control`);
      { const n = (await visibleTickCounts(dialog)).xs.length; check(n >= 2 && n <= 10, `${vp.name}: enlarged 2h graph has ${n} visible time labels`); }
      await page.keyboard.press('Escape');
      await page.waitForTimeout(80);
      check(!(await page.locator('.graph-viewer:target').count()), `${vp.name}: Escape did not close graph zoom`);
      { const active = await page.evaluate(() => (document.activeElement?.tagName + '.' + document.activeElement?.className + '#' + document.activeElement?.id)); check(await zoom.evaluate((el) => el === document.activeElement), `${vp.name}: Escape did not return focus to the zoom icon; active=${active}`); }
      await zoom.click();
      check(await page.locator('.graph-viewer:target').isVisible(), `${vp.name}: zoom did not reopen`);
      await page.goBack();
      await page.waitForTimeout(80);
      check(!(await page.locator('.graph-viewer:target').count()), `${vp.name}: browser Back did not close graph zoom`);
      check(await zoom.evaluate((el) => el === document.activeElement), `${vp.name}: browser Back did not return focus`);
      await zoom.click();
      await page.mouse.click(2, 2);
      await page.waitForTimeout(80);
      check(!(await page.locator('.graph-viewer:target').count()), `${vp.name}: backdrop did not close graph zoom`);
      await zoom.click();
      await page.locator('.graph-viewer:target .graph-close').click();
      check(!(await page.locator('.graph-viewer:target').count()), `${vp.name}: close button did not close graph zoom`);
    } catch (e) { check(false, `${vp.name}: graph zoom: ${String(e.message).split('\n')[0]}`); }
    // Issue 35 regression: reverse Pair graphs belong to Reverse Pair. Zooming
    // or deep-linking one must keep that category visible, keep the range
    // control in the viewer, and return focus to its zoom icon on Escape.
    await page.goto(base + '/pair?src=ams&dst=fra&range=24h', { waitUntil: 'load' });
    await page.locator('#tab-reverse').click();
    const reverseZoom = page.locator('a.chart-zoom[href="#graph-reverse-tcp"]').first();
    check((await reverseZoom.count()) > 0, `${vp.name}: reverse Pair chart has no zoom icon`);
    if ((await reverseZoom.count()) > 0) try {
      page.setDefaultTimeout(6000);
      await reverseZoom.click();
      let dialog = page.locator('.graph-viewer:target');
      check(await dialog.isVisible(), `${vp.name}: reverse graph zoom did not open its dialog`);
      check(page.url().includes('range=24h') && page.url().includes('#graph-reverse-tcp'), `${vp.name}: reverse zoom URL lost range/graph: ${page.url()}`);
      check(await page.evaluate(() => document.querySelector('.pair-tabs [role=tab][aria-selected=true]')?.dataset.tab === 'reverse' && !document.querySelector('#panel-reverse')?.hidden), `${vp.name}: reverse graph zoom switched away from Reverse Pair`);
      check(await dialog.locator('.chart-large svg').isVisible(), `${vp.name}: reverse graph viewer is hidden`);
      await page.waitForFunction(() => document.querySelector('.graph-viewer:target .graph-close') === document.activeElement);
      await Promise.all([
        page.waitForNavigation({ waitUntil: 'load' }),
        dialog.locator('nav[aria-label="Enlarged graph history range"] a').first().click(),
      ]);
      dialog = page.locator('.graph-viewer:target');
      await dialog.locator('.chart-large svg').waitFor();
      await page.waitForTimeout(100);
      check(await dialog.isVisible(), `${vp.name}: in-viewer range change closed the reverse graph`);
      check(page.url().includes('range=2h') && page.url().includes('#graph-reverse-tcp'), `${vp.name}: reverse range change lost graph state: ${page.url()}`);
      check(await page.evaluate(() => document.querySelector('.pair-tabs [role=tab][aria-selected=true]')?.dataset.tab === 'reverse' && !document.querySelector('#panel-reverse')?.hidden), `${vp.name}: reverse range change switched away from Reverse Pair`);
      check((await dialog.locator('nav[aria-label="Enlarged graph history range"] a[aria-current]').innerText()) === '2h', `${vp.name}: reverse in-viewer 2h control is not current`);
      await page.keyboard.press('Escape');
      await page.waitForTimeout(80);
      check(!(await page.locator('.graph-viewer:target').count()), `${vp.name}: Escape did not close reverse graph zoom`);
      check(await page.evaluate(() => document.querySelector('.pair-tabs [role=tab][aria-selected=true]')?.dataset.tab === 'reverse' && !document.querySelector('#panel-reverse')?.hidden), `${vp.name}: Escape from reverse graph hid Reverse Pair`);
      check(await page.locator('a.chart-zoom[href="#graph-reverse-tcp"]').evaluate((el) => el === document.activeElement), `${vp.name}: Escape did not return focus to the reverse zoom icon`);
      // A direct deep link to a reverse graph opens Reverse Pair with it visible.
      await page.goto('about:blank');
      await page.goto(base + '/pair?src=ams&dst=fra&range=2h#graph-reverse-tcp', { waitUntil: 'load' });
      await page.waitForTimeout(120);
      check(await page.evaluate(() => document.querySelector('.pair-tabs [role=tab][aria-selected=true]')?.dataset.tab === 'reverse' && !document.querySelector('#panel-reverse')?.hidden), `${vp.name}: #graph-reverse deep link did not select Reverse Pair`);
      check(await page.locator('.graph-viewer:target').isVisible(), `${vp.name}: #graph-reverse deep link did not show the reverse graph`);
      check(await page.locator('.graph-viewer:target .chart-large svg').isVisible(), `${vp.name}: #graph-reverse deep link graph is hidden`);
      await page.waitForFunction(() => document.querySelector('.graph-viewer:target .graph-close') === document.activeElement);
      await page.keyboard.press('Escape');
      await page.waitForTimeout(80);
      check(!(await page.locator('.graph-viewer:target').count()), `${vp.name}: Escape did not close #graph-reverse deep link`);
      check(await page.evaluate(() => document.querySelector('.pair-tabs [role=tab][aria-selected=true]')?.dataset.tab === 'reverse'), `${vp.name}: Escape from #graph-reverse deep link left Reverse Pair`);
      check(await page.locator('a.chart-zoom[href="#graph-reverse-tcp"]').evaluate((el) => el === document.activeElement), `${vp.name}: Escape from #graph-reverse deep link did not return focus to the reverse zoom icon`);
    } catch (e) { check(false, `${vp.name}: reverse graph zoom: ${String(e.message).split('\n')[0]}`); }
    // Archived enlarged view keeps its Window controls reachable at phone width.
    try {
      const model = await apiPair(page, '/api/pair?src=ams&dst=fra&range=24h');
      const to = model.history.to;
      await page.goto(`${base}/pair?src=ams&dst=fra&range=24h&window=${to - 60}#graph-forward-tcp`, { waitUntil: 'load' });
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      await page.waitForTimeout(100);
      const fit = await page.evaluate(() => {
        const dlg = document.querySelector('.graph-viewer:target');
        const modal = dlg.querySelector('.graph-modal').getBoundingClientRect();
        const steps = [...dlg.querySelectorAll('.graph-window-nav .graph-step')].map((s) => s.getBoundingClientRect());
        const close = dlg.querySelector('.graph-close').getBoundingClientRect();
        return {
          vw: innerWidth, vh: innerHeight,
          overflow: document.documentElement.scrollWidth - innerWidth,
          modal: { l: modal.left, t: modal.top, r: modal.right, b: modal.bottom },
          steps: steps.map((r) => ({ l: r.left, r: r.right, t: r.top, b: r.bottom, h: r.height })),
          close: { w: close.width, h: close.height },
        };
      });
      check(fit.overflow <= 1, `${vp.name}: archived graph overflows sideways by ${fit.overflow}px`);
      check(fit.modal.l >= -1 && fit.modal.r <= fit.vw + 1 && fit.modal.t >= -1 && fit.modal.b <= fit.vh + 1, `${vp.name}: archived graph modal outside viewport ${JSON.stringify(fit.modal)}`);
      check(fit.steps.length >= 1 && fit.steps.every((r) => r.l >= -1 && r.r <= fit.vw + 1 && r.h >= 36), `${vp.name}: archived Window controls outside viewport ${JSON.stringify(fit.steps)}`);
      check(fit.close.w >= 44 && fit.close.h >= 44, `${vp.name}: archived graph close target is under 44px`);
    } catch (e) { check(false, `${vp.name}: archived graph: ${String(e.message).split('\n')[0]}`); }
    await ctx.close();
  }
  // Issue 35: the Pair drill-down is a viewport-constrained dialog. Keyboard opens it,
  // arrows switch categories, Tab stays inside, Escape returns to the Matrix, and the
  // Summary fits at a desktop size while staying usable at 200% zoom and phone widths.
  for (const screen of [
    { name: 'desktop', width: 1440, height: 900, openFromMatrix: true, summaryFits: true },
    { name: 'desktop-200pct', width: 720, height: 450, openFromMatrix: false, summaryFits: false },
  ]) {
    const ctx = await browser.newContext({ viewport: { width: screen.width, height: screen.height } });
    const page = await ctx.newPage();
    try {
      page.setDefaultTimeout(5000);
      if (screen.openFromMatrix) {
        await page.goto(base + '/', { waitUntil: 'load' });
        await page.locator('td[data-src="ams"][data-dst="fra"] a.open').first().focus();
        await Promise.all([
          page.waitForNavigation({ waitUntil: 'load' }),
          page.keyboard.press('Enter'),
        ]);
        check(page.url().includes('/pair?src=ams&dst=fra'), `${screen.name}: Enter on a Matrix cell did not open its Pair`);
        await page.waitForTimeout(60);
        check(await page.evaluate(() => !!document.activeElement?.closest('.pair-box')), `${screen.name}: focus did not move into the Pair dialog`);
      } else {
        await page.goto(base + '/pair?src=ams&dst=fra', { waitUntil: 'load' });
        await page.waitForTimeout(60);
      }
      const shape = await page.evaluate(() => {
        const dialog = document.querySelector('.pair-dialog');
        const box = dialog.querySelector('.pair-box');
        const rect = (el) => { const r = el.getBoundingClientRect(); return { l: r.left, t: r.top, r: r.right, b: r.bottom, w: r.width, h: r.height }; };
        const tabs = [...dialog.querySelectorAll('[role=tab]')];
        const panel = document.querySelector('#panel-summary');
        const style = getComputedStyle(panel);
        return {
          box: rect(box),
          tabs: tabs.map((t) => ({ text: t.textContent.trim(), selected: t.getAttribute('aria-selected'), r: rect(t) })),
          panel: { r: rect(panel), overflowY: style.overflowY, scrollH: panel.scrollHeight, clientH: panel.clientHeight },
          vw: innerWidth, vh: innerHeight,
          bodyOverflow: getComputedStyle(document.body).overflow,
          aria: {
            modal: dialog.getAttribute('aria-modal'),
            labelled: document.getElementById(dialog.getAttribute('aria-labelledby'))?.textContent.trim(),
            tabsLabelled: document.querySelector('[role=tablist]')?.getAttribute('aria-label'),
            panels: [...dialog.querySelectorAll('[role=tabpanel]')].map((p) => !!document.getElementById(p.getAttribute('aria-labelledby'))),
          },
        };
      });
      check(shape.box.l >= -1 && shape.box.t >= -1 && shape.box.r <= shape.vw + 1 && shape.box.b <= shape.vh + 1, `${screen.name}: Pair dialog is not constrained to the viewport ${JSON.stringify(shape.box)}`);
      check(shape.tabs.length === 5 && shape.tabs.every((t) => t.r.l >= -1 && t.r.r <= shape.vw + 1 && t.r.t >= -1 && t.r.b <= shape.vh + 1), `${screen.name}: a Pair tab is outside the viewport ${JSON.stringify(shape.tabs)}`);
      check(shape.tabs[0].selected === 'true' && shape.tabs[0].text === 'Summary Health', `${screen.name}: Summary Health is not selected first`);
      check(shape.panel.overflowY === 'auto' && shape.panel.r.t >= shape.tabs[0].r.b - 1 && shape.panel.r.b <= shape.box.b + 1, `${screen.name}: the active category is not contained inside the dialog`);
      check(shape.bodyOverflow === 'hidden', `${screen.name}: the page behind the dialog still scrolls`);
      check(shape.aria.modal === 'true' && shape.aria.labelled?.includes('ams') && shape.aria.tabsLabelled && shape.aria.panels.every(Boolean), `${screen.name}: dialog/tab labels are missing ${JSON.stringify(shape.aria)}`);
      if (shots) await page.screenshot({ path: `${shots}/${screen.name}-pair-dialog.png`, fullPage: false });
      if (screen.summaryFits) {
        check(shape.panel.scrollH <= shape.panel.clientH + 2, `${screen.name}: Summary Health needs scrolling at desktop (${shape.panel.scrollH} > ${shape.panel.clientH})`);
      } else {
        // At 200% zoom the Summary may scroll, but only inside its own category.
        await page.locator('#panel-summary').evaluate((el) => { el.scrollTop = el.scrollHeight; });
        const scrolled = await page.evaluate(() => {
          const box = document.querySelector('.pair-box').getBoundingClientRect();
          const tabs = document.querySelector('.pair-tabs').getBoundingClientRect();
          const panel = document.querySelector('#panel-summary');
          return { top: panel.scrollTop, boxBottom: box.bottom, tabsTop: tabs.top, boxTop: box.top, winY: scrollY, vh: innerHeight };
        });
        check(scrolled.boxBottom <= scrolled.vh + 1 && scrolled.tabsTop >= scrolled.boxTop - 1, `${screen.name}: scrolling Summary moved the dialog or tabs ${JSON.stringify(scrolled)}`);
        check(scrolled.winY === 0, `${screen.name}: the window scrolled behind the dialog`);
      }
      // Every category is directly selectable and long content stays inside it.
      for (const name of ['graphs', 'history', 'reverse', 'traces', 'summary']) {
        await page.locator(`#tab-${name}`).click();
        const state = await page.evaluate((name) => {
          const tabs = [...document.querySelectorAll('.pair-tabs [role=tab]')];
          const selected = tabs.find((t) => t.getAttribute('aria-selected') === 'true');
          const panel = document.querySelector(`#panel-${name}`);
          const box = document.querySelector('.pair-box').getBoundingClientRect();
          const tabBar = document.querySelector('.pair-tabs').getBoundingClientRect();
          const before = panel.scrollTop;
          panel.scrollTop = panel.scrollHeight;
          const after = panel.scrollTop;
          return {
            selected: selected?.dataset.tab,
            visible: !panel.hidden && panel.offsetParent !== null,
            othersHidden: [...document.querySelectorAll('[role=tabpanel]')].filter((p) => p.dataset.panel !== name).every((p) => p.hidden),
            contained: panel.getBoundingClientRect().bottom <= box.bottom + 1 && panel.getBoundingClientRect().top >= tabBar.bottom - 2,
            overflowY: getComputedStyle(panel).overflowY,
            scrolled: after - before,
            winY: scrollY,
          };
        }, name);
        check(state.selected === name && state.visible && state.othersHidden, `${screen.name}: tab ${name} did not show only its category ${JSON.stringify(state)}`);
        check(state.contained && state.overflowY === 'auto', `${screen.name}: tab ${name} content is not contained ${JSON.stringify(state)}`);
        check(state.winY === 0, `${screen.name}: tab ${name} scrolled the page behind the dialog`);
      }
      // Arrow keys move between tabs with roving focus; Tab stays inside the dialog.
      await page.locator('#tab-summary').focus();
      await page.keyboard.press('ArrowRight');
      check(await page.evaluate(() => document.activeElement?.id === 'tab-graphs' && document.getElementById('tab-graphs').getAttribute('aria-selected') === 'true' && !document.getElementById('panel-graphs').hidden), `${screen.name}: ArrowRight did not switch to Graphs`);
      await page.keyboard.press('End');
      check(await page.evaluate(() => document.getElementById('tab-traces').getAttribute('aria-selected') === 'true' && !document.getElementById('panel-traces').hidden), `${screen.name}: End did not switch to Traces`);
      await page.keyboard.press('Home');
      check(await page.evaluate(() => document.getElementById('tab-summary').getAttribute('aria-selected') === 'true'), `${screen.name}: Home did not switch to Summary Health`);
      let trapped = true;
      for (let i = 0; i < 16; i++) {
        await page.keyboard.press('Tab');
        if (!(await page.evaluate(() => !!document.activeElement?.closest('.pair-box')))) trapped = false;
      }
      check(trapped, `${screen.name}: Tab escaped the Pair dialog`);
      // Escape returns to the Matrix, leaving no dialog behind.
      await Promise.all([
        page.waitForNavigation({ waitUntil: 'load' }),
        page.keyboard.press('Escape'),
      ]);
      const back = await page.evaluate(() => ({ path: location.pathname, dialog: !!document.querySelector('.pair-dialog'), matrix: !!document.querySelector('table.mx') }));
      check(back.path === '/' && !back.dialog && back.matrix, `${screen.name}: Escape did not return to the Matrix ${JSON.stringify(back)}`);
      if (screen.openFromMatrix) {
        check(page.url().includes('family=ipv4') && page.url().includes('protocol=tcp'), `${screen.name}: Escape lost the Matrix family/protocol context: ${page.url()}`);
      }
    } catch (e) {
      check(false, `${screen.name}: Pair dialog: ${String(e.message).split('\n')[0]}`);
    }
    await ctx.close();
  }
  // Issue #50: enlarged graphs at desktop width: adaptive non-colliding UTC
  // X ticks and rounded ms Y ticks, normal-sized text, ~3 CSS px p50, hairline
  // grid, dashed light Baseline, preserved loss/Stale/one-way semantics;
  // hover crosshair/marker/full metrics; persistent dialog across live refresh;
  // archived Left/Right Window navigation and boundaries.
  {
    const ctx = await browser.newContext({ viewport: { width: 1440, height: 1100 } });
    const page = await ctx.newPage();
    page.setDefaultTimeout(8000);
    try {
      for (const target of [
        { name: 'tcp-24h', path: '/pair?src=ams&dst=fra&range=24h', hash: '#graph-forward-tcp', date: true },
        { name: 'tcp-2h', path: '/pair?src=ams&dst=fra&range=2h', hash: '#graph-forward-tcp', date: false },
        { name: 'stamp-24h', path: '/pair?src=ams&dst=fra&protocol=stamp&range=24h', hash: '#graph-forward-stamp', date: true },
        { name: 'stamp-delay-24h', path: '/pair?src=ams&dst=fra&protocol=stamp&range=24h', hash: '#graph-forward-stamp-delay', date: true },
      ]) {
        try {
          await openGraph(page, target.path, target.hash);
          const d = await page.evaluate(() => {
            const dlg = document.querySelector('.graph-viewer:target');
            const svg = dlg.querySelector('.chart-large svg');
            const scale = Math.abs(svg.getScreenCTM().d);
            const visible = (sel) => [...svg.querySelectorAll(sel)].filter((n) => getComputedStyle(n).display !== 'none' && n.getBoundingClientRect().width > 0);
            const xs = visible('text.time');
            const ys = visible('text.y');
            const overlap = (nodes) => {
              const boxes = nodes.map((n) => n.getBoundingClientRect());
              for (let i = 0; i < boxes.length; i++) for (let j = i + 1; j < boxes.length; j++) {
                if (boxes[i].left < boxes[j].right && boxes[j].left < boxes[i].right && boxes[i].top < boxes[j].bottom && boxes[j].top < boxes[i].bottom) return true;
              }
              return false;
            };
            const srect = svg.getBoundingClientRect();
            const out = [...xs, ...ys].some((n) => {
              const r = n.getBoundingClientRect();
              return r.left < srect.left - 1 || r.right > srect.right + 1 || r.top < srect.top - 1 || r.bottom > srect.bottom + 1;
            });
            const caption = dlg.querySelector('.chart-large .graph-caption b');
            const p50 = svg.querySelector('path.p50') || svg.querySelector('path.one-way-forward');
            const grid = svg.querySelector('line.grid');
            const baseline = svg.querySelector('line.baseline');
            const stale = svg.querySelector('rect.stale');
            const lossEl = svg.querySelector('rect.loss');
            const parseY = (s) => Number(s.replace(/\u2212/g, '-').replace(/^\+/, '').replace(/\s*ms$/, ''));
            const unit = svg.querySelector('text.unit');
            const unitOverlap = unit ? [...xs, ...ys].some((n) => {
              const a = unit.getBoundingClientRect(), b = n.getBoundingClientRect();
              return a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom;
            }) : false;
            const lossRects = [...svg.querySelectorAll('rect.loss')].map((n) => n.getBoundingClientRect());
            const minLossWidth = lossRects.length ? Math.min(...lossRects.map((r) => r.width)) : null;
            const staleRects = [...svg.querySelectorAll('rect.stale')].map((n) => n.getBoundingClientRect());
            const minStaleWidth = staleRects.length ? Math.min(...staleRects.map((r) => r.width)) : null;
            const vgrids = [...svg.querySelectorAll('line.grid.vgrid')].filter((n) => n.getBoundingClientRect().height > 0).length;
            const legendText = dlg.querySelector('.chart-large .chart-legend')?.textContent || '';
            const dlgName = document.getElementById(dlg.getAttribute('aria-labelledby') || '')?.textContent || '';
            return {
              unitLegend: legendText.includes('Y axis in ms'),
              dlgRole: dlg.getAttribute('role'), dlgModal: dlg.getAttribute('aria-modal'), dlgName,
              xtexts: xs.map((n) => n.textContent),
              ytexts: ys.map((n) => n.textContent),
              xoverlap: overlap(xs), yoverlap: overlap(ys), out, unitOverlap, minLossWidth, minStaleWidth, vgrids,
              svgWidth: srect.width, viewWidth: innerWidth,
              axisSize: parseFloat(getComputedStyle(xs[0] || svg.querySelector('text')).fontSize) * scale,
              caption: parseFloat(getComputedStyle(caption).fontSize),
              p50: getComputedStyle(p50).strokeWidth,
              p50ve: getComputedStyle(p50).vectorEffect,
              grid: parseFloat(getComputedStyle(grid).strokeWidth),
              gridve: getComputedStyle(grid).vectorEffect,
              baseline: baseline ? parseFloat(getComputedStyle(baseline).strokeWidth) : null,
              baselineDash: baseline ? getComputedStyle(baseline).strokeDasharray : null,
              baselineve: baseline ? getComputedStyle(baseline).vectorEffect : null,
              staleFill: stale ? stale.getAttribute('fill') : null,
              staleStroke: stale ? parseFloat(getComputedStyle(stale).strokeWidth) : null,
              staleVe: stale ? getComputedStyle(stale).vectorEffect : null,
              lossStroke: lossEl ? parseFloat(getComputedStyle(lossEl).strokeWidth) : null,
              lossVe: lossEl ? getComputedStyle(lossEl).vectorEffect : null,
              p50Points: (p50.getAttribute('d') || '').match(/M/g)?.length || 0,
              loss: svg.querySelectorAll('rect.loss').length,
              haystack: svg.textContent,
              legend: dlg.querySelector('.chart-large .loss-legend')?.textContent || '',
              note: dlg.querySelector('.chart-large .one-way-note')?.textContent || '',
              paths: svg.querySelectorAll('path').length,
              metaHidden: !document.querySelector('meta[http-equiv="refresh"]') && !!document.querySelector('meta[name="pingmesh-refresh"]'),
            };
          });
          check(d.xtexts.length >= 6 && d.xtexts.length <= 10, `${target.name}: visible X ticks ${d.xtexts.length}: ${d.xtexts}`);
          check(d.ytexts.length >= 5 && d.ytexts.length <= 7, `${target.name}: visible Y ticks ${d.ytexts.length}: ${d.ytexts}`);
          check(new Set(d.xtexts).size === d.xtexts.length, `${target.name}: duplicate X labels ${d.xtexts}`);
          check(new Set(d.ytexts).size === d.ytexts.length, `${target.name}: duplicate Y labels ${d.ytexts}`);
          check(!d.xoverlap && !d.yoverlap, `${target.name}: axis labels collide`);
          check(!d.unitOverlap, `${target.name}: ms unit collides with an axis label`);
          check(d.unitLegend, `${target.name}: Y axis unit legend missing`);
          check(d.dlgRole === 'dialog' && d.dlgModal === 'true' && d.dlgName.includes('ams') && d.dlgName.includes('fra'), `${target.name}: enlarged dialog ARIA semantics/name: ${JSON.stringify({role: d.dlgRole, modal: d.dlgModal, name: d.dlgName})}`);
          check(!d.out, `${target.name}: axis labels escape the SVG`);
          check(d.xtexts.every((t) => t.endsWith('UTC')), `${target.name}: X labels need UTC: ${d.xtexts}`);
          if (target.date) {
            check(d.xtexts.some((t) => /\d\d-\d\d/.test(t)), `${target.name}: cross-day labels need dates: ${d.xtexts}`);
            check(d.xtexts.some((t) => t.includes('00:00 UTC')), `${target.name}: 24h axis dropped UTC midnight: ${d.xtexts}`);
          }
          if (target.name === 'stamp-delay-24h') {
            check(d.ytexts.includes('0') && d.ytexts.some((y) => y.startsWith('+')) && d.ytexts.some((y) => y.startsWith('\u2212')), `${target.name}: signed Y ticks ${d.ytexts}`);
            check(d.note.includes('relative movements'), `${target.name}: one-way note missing`);
            check(d.paths >= 2, `${target.name}: missing one-way paths`);
          } else {
            check(d.ytexts[0] === '0', `${target.name}: Y axis must start at 0: ${d.ytexts}`);
          }
          check(Math.abs(d.axisSize - d.caption) <= 1, `${target.name}: text size ${d.axisSize} vs caption ${d.caption}`);
          const p50Expected = target.name === 'stamp-delay-24h' ? '2.75px' : '3px';
          check(d.p50 === p50Expected && d.p50ve === 'non-scaling-stroke', `${target.name}: p50 stroke ${d.p50}/${d.p50ve}`);
          check(d.grid <= 1.5 && d.gridve === 'non-scaling-stroke', `${target.name}: grid stroke ${d.grid}/${d.gridve}`);
          if (target.name !== 'stamp-delay-24h') {
            check(d.baseline < parseFloat(d.p50) && d.baselineDash !== 'none' && d.baselineve === 'non-scaling-stroke', `${target.name}: baseline ${d.baseline}/${d.baselineDash}`);
          }
          check(d.svgWidth >= 0.8 * d.viewWidth, `${target.name}: enlarged plot width ${d.svgWidth} of ${d.viewWidth}`);
          if (target.name === 'tcp-24h' || target.name === 'tcp-2h') {
            check(d.staleFill && d.staleFill.startsWith('url('), `${target.name}: Stale rectangle is not hatched: ${d.staleFill}`);
            check(d.staleStroke >= 1 && d.staleVe === 'non-scaling-stroke', `${target.name}: Stale band outline ${d.staleStroke}/${d.staleVe}`);
            check(d.loss > 0, `${target.name}: loss bars missing`);
            check(d.minLossWidth >= 1.5, `${target.name}: loss bars are too narrow to see (${d.minLossWidth}px)`);
            check(d.lossStroke >= 1 && d.lossVe === 'non-scaling-stroke', `${target.name}: loss bar outline ${d.lossStroke}/${d.lossVe}`);
            check(d.minStaleWidth != null && d.minStaleWidth >= 1.5, `${target.name}: Stale band is too narrow to read (${d.minStaleWidth}px)`);
            check(d.vgrids > 0, `${target.name}: vertical time grid guides missing`);
            check(d.p50Points >= 1, `${target.name}: p50 path missing`);
          }
          if (target.name === 'stamp-24h') {
            check(d.staleFill && d.staleFill.startsWith('url('), `${target.name}: Stale rectangle is not hatched`);
            check(d.staleStroke >= 1 && d.staleVe === 'non-scaling-stroke', `${target.name}: STAMP Stale outline ${d.staleStroke}/${d.staleVe}`);
            check(d.lossStroke >= 1 && d.lossVe === 'non-scaling-stroke', `${target.name}: STAMP loss outline ${d.lossStroke}/${d.lossVe}`);
            check(d.legend.includes('Forward leg ams'), `${target.name}: STAMP legend missing: ${d.legend}`);
            check(d.haystack.includes('Forward loss on ams'), `${target.name}: STAMP loss bar titles missing`);
          }
          if (shots && target.name === 'tcp-24h') await page.screenshot({ path: `${shots}/desktop-pair-graph-24h.png`, fullPage: false });
          if (shots && target.name === 'tcp-2h') await page.screenshot({ path: `${shots}/desktop-pair-graph-2h.png`, fullPage: false });
          if (shots && target.name === 'stamp-24h') await page.screenshot({ path: `${shots}/desktop-pair-graph-stamp-24h.png`, fullPage: false });
        } catch (e) { check(false, `desktop enlarged ${target.name}: ${String(e.message).split('\n')[0]}`); }
      }
    } catch (e) { check(false, `desktop enlarged graphs: ${String(e.message).split('\n')[0]}`); }

    // Laptop width: still 6-10 non-colliding X ticks with dates and midnight.
    try {
      await page.setViewportSize({ width: 1024, height: 768 });
      for (const target of [
        { name: 'tcp-24h-1024', path: '/pair?src=ams&dst=fra&range=24h', hash: '#graph-forward-tcp', date: true },
        { name: 'tcp-2h-1024', path: '/pair?src=ams&dst=fra&range=2h', hash: '#graph-forward-tcp', date: false },
      ]) {
        await openGraph(page, target.path, target.hash);
        const d = await page.evaluate(() => {
          const dlg = document.querySelector('.graph-viewer:target');
          const svg = dlg.querySelector('.chart-large svg');
          const visible = (sel) => [...svg.querySelectorAll(sel)].filter((n) => getComputedStyle(n).display !== 'none' && n.getBoundingClientRect().width > 0);
          const xs = visible('text.time'), ys = visible('text.y');
          const overlap = (nodes) => {
            const boxes = nodes.map((n) => n.getBoundingClientRect());
            for (let i = 0; i < boxes.length; i++) for (let j = i + 1; j < boxes.length; j++) {
              if (boxes[i].left < boxes[j].right && boxes[j].left < boxes[i].right && boxes[i].top < boxes[j].bottom && boxes[j].top < boxes[i].bottom) return true;
            }
            return false;
          };
          const srect = svg.getBoundingClientRect();
          const out = [...xs, ...ys].some((n) => { const r = n.getBoundingClientRect(); return r.left < srect.left - 1 || r.right > srect.right + 1 || r.top < srect.top - 1 || r.bottom > srect.bottom + 1; });
          return { xtexts: xs.map((n) => n.textContent), ycount: ys.length, xoverlap: overlap(xs), yoverlap: overlap(ys), out };
        });
        check(d.xtexts.length >= 6 && d.xtexts.length <= 10, `${target.name}: visible X ticks ${d.xtexts.length}: ${d.xtexts}`);
        check(d.ycount >= 5 && d.ycount <= 7, `${target.name}: visible Y ticks ${d.ycount}`);
        check(!d.xoverlap && !d.yoverlap && !d.out, `${target.name}: labels collide/escape at 1024: ${JSON.stringify(d)}`);
        if (target.date) {
          check(d.xtexts.some((t) => t.includes('00:00 UTC')), `${target.name}: midnight dropped: ${d.xtexts}`);
          check(d.xtexts.some((t) => /\d\d-\d\d/.test(t)), `${target.name}: dates dropped: ${d.xtexts}`);
        }
      }
      await page.setViewportSize({ width: 1440, height: 1100 });
    } catch (e) { check(false, `1024 enlarged graphs: ${String(e.message).split('\n')[0]}`); }

    // Hover crosshair, marker and full metrics; honest Stale, no-data and all-lost states.
    try {
      const model = await apiPair(page, '/api/pair?src=ams&dst=fra&range=2h');
      const hist = model.forward.protocols.find((p) => p.protocol === 'tcp');
      const last = hist.windows.length - 1;
      await openGraph(page, '/pair?src=ams&dst=fra&range=2h', '#graph-forward-tcp');
      await hoverIndex(page, last);
      const newest = hist.windows[last];
      const tip = await waitTooltip(page, newest.window_start);
      check(tip.time === utcSecond(newest.window_start), `hover timestamp: ${tip.time}`);
      check(tip.state === 'ok' && tip.attrsTip.p50 === `${newest.p50_ms.toFixed(1)} ms`, `hover p50: ${JSON.stringify(tip.attrsTip)}`);
      check(tip.attrsTip.baseline === `${hist.baseline_ms.toFixed(1)} ms`, `hover baseline: ${tip.attrsTip.baseline}`);
      const drift = newest.p50_ms - hist.baseline_ms;
      const driftZero = Math.abs(drift) < 0.05 ? 0 : drift;
      const driftText = `${driftZero < 0 ? '\u2212' : '+'}${Math.abs(driftZero).toFixed(1)} ms`;
      check(tip.attrsTip.drift === driftText, `hover drift: ${tip.attrsTip.drift} vs ${driftText}`);
      check(tip.attrsTip.sent === '60' && tip.attrsTip.answered === '50', `hover counts: ${JSON.stringify(tip.attrsTip)}`);
      check(tip.attrsTip.loss === '10 lost (16.7%)', `hover loss: ${tip.attrsTip.loss}`);
      check(tip.rect.left >= 0 && tip.rect.top >= 0 && tip.rect.right <= 1440 && tip.rect.bottom <= 1100, `tooltip outside viewport ${JSON.stringify(tip.rect)}`);
      const marker = await page.evaluate(() => {
        const dlg = document.querySelector('.graph-viewer:target');
        const svg = dlg.querySelector('.chart-large svg');
        const c = dlg.querySelector('circle.point-marker[data-series="p50"]');
        const l = dlg.querySelector('line.crosshair');
        const left = Number(svg.dataset.plotLeft), right = Number(svg.dataset.plotRight), top = Number(svg.dataset.plotTop), bottom = Number(svg.dataset.plotBottom);
        const cx = Number(c?.getAttribute('cx')), cy = Number(c?.getAttribute('cy'));
        return {
          visible: !!c && c.style.display !== 'none' && getComputedStyle(c).display !== 'none',
          ws: c?.getAttribute('data-window-start'), crossWs: l?.getAttribute('data-window-start'),
          crossX: Number(l?.getAttribute('x1')), cx, cy,
          inside: cx >= left && cx <= right && cy >= top && cy <= bottom,
        };
      });
      check(marker.visible && marker.ws === String(newest.window_start) && marker.crossWs === String(newest.window_start), `hover marker/crosshair ${JSON.stringify(marker)}`);
      check(Math.abs(marker.crossX - marker.cx) < 0.1 && marker.inside, `hover marker position ${JSON.stringify(marker)}`);
      const hoverStyle = await page.evaluate(() => {
        const dlg = document.querySelector('.graph-viewer:target');
        const line = dlg.querySelector('line.crosshair');
        const markerEl = dlg.querySelector('circle.point-marker[data-series="p50"]');
        const cs = (el) => getComputedStyle(el);
        return {
          stroke: cs(line).stroke,
          dash: cs(line).strokeDasharray,
          lineVe: cs(line).vectorEffect,
          fill: cs(markerEl).fill,
          markerStroke: cs(markerEl).stroke,
          markerVe: cs(markerEl).vectorEffect,
        };
      });
      check(hoverStyle.stroke !== 'none' && hoverStyle.dash !== 'none' && hoverStyle.lineVe === 'non-scaling-stroke', `enlarged crosshair style: ${JSON.stringify(hoverStyle)}`);
      check(hoverStyle.fill !== 'rgb(0, 0, 0)' && hoverStyle.markerStroke !== 'none' && hoverStyle.markerVe === 'non-scaling-stroke', `enlarged marker style: ${JSON.stringify(hoverStyle)}`);
      // Move to an older measured Window: tooltip/marker update.
      const cleanIdx = hist.windows.map((p, i) => ({ p, i })).filter((x) => !x.p.stale && x.p.p50_ms != null && x.i !== last).pop()?.i;
      if (cleanIdx != null) {
        await hoverIndex(page, cleanIdx);
        const tip2 = await waitTooltip(page, hist.windows[cleanIdx].window_start);
        check(tip2.ws !== String(newest.window_start) && tip2.attrsTip.sent === '60', `hover did not update: ${JSON.stringify(tip2)}`);
      }
      // Leaving the plot dismisses the tooltip and crosshair.
      await page.locator('.graph-viewer:target .graph-viewer-bar h3').hover();
      await page.waitForTimeout(100);
      check(await page.evaluate(() => {
        const t = document.querySelector('.chart-tip');
        const layer = document.querySelector('.graph-viewer:target g.hover-layer');
        return (!t || t.hidden) && (!layer || layer.style.display === 'none');
      }), 'hover tooltip did not dismiss when leaving the plot');
      // Stale Window: explicit state, dashes, no invented zero, no marker.
      const staleIdx = hist.windows.findIndex((p) => p.stale);
      if (staleIdx >= 0) {
        await hoverIndex(page, staleIdx);
        const st = await waitTooltip(page, hist.windows[staleIdx].window_start);
        check(st.state === 'stale' && /Stale/.test(st.stateText), `stale tooltip state: ${JSON.stringify(st)}`);
        check(st.attrsTip.p50 === '\u2013' && st.attrsTip.loss === '\u2013', `stale invented values: ${JSON.stringify(st.attrsTip)}`);
        const hasMarker = await page.evaluate(() => {
          const c = document.querySelector('.graph-viewer:target circle.point-marker[data-series="p50"]');
          return !!c && c.style.display !== 'none' && getComputedStyle(c).display !== 'none';
        });
        check(!hasMarker, 'stale Window drew a p50 marker');
      }
      // Tooltip clamps at the right edge and near the bottom of the plot.
      await hoverIndex(page, last, 0.95);
      const edgeTip = await waitTooltip(page, newest.window_start);
      check(edgeTip.rect.left >= 0 && edgeTip.rect.top >= 0 && edgeTip.rect.right <= 1440 && edgeTip.rect.bottom <= 1100, `edge tooltip outside viewport ${JSON.stringify(edgeTip.rect)}`);
    } catch (e) { check(false, `desktop hover: ${String(e.message).split('\n')[0]}`); }

    try {
      // All-lost Window (ams -> lhr unanswered): no p50/Baseline zeroes, no marker.
      const lmodel = await apiPair(page, '/api/pair?src=ams&dst=lhr&range=2h');
      const lhist = lmodel.forward.protocols.find((p) => p.protocol === 'tcp');
      const lIdx = lhist.windows.length - 1;
      await openGraph(page, '/pair?src=ams&dst=lhr&range=2h', '#graph-forward-tcp');
      await hoverIndex(page, lIdx);
      const lt = await waitTooltip(page, lhist.windows[lIdx].window_start);
      check(lt.state === 'all-lost' && lt.attrsTip.p50 === 'no answers', `all-lost state: ${JSON.stringify(lt)}`);
      check(lt.attrsTip.baseline === 'not available' && lt.attrsTip.sent === '60' && lt.attrsTip.answered === '0', `all-lost counts: ${JSON.stringify(lt.attrsTip)}`);
      check(lt.attrsTip.loss === '60 lost (100.0%)', `all-lost loss: ${lt.attrsTip.loss}`);
      const lMarker = await page.evaluate(() => {
        const c = document.querySelector('.graph-viewer:target circle.point-marker[data-series="p50"]');
        return !!c && c.style.display !== 'none' && getComputedStyle(c).display !== 'none';
      });
      check(!lMarker, 'all-lost Window drew a p50 marker');
      // Non-stale no-data Window (ams -> mia at k=0): explicit no-data, no zeroes.
      const mmodel = await apiPair(page, '/api/pair?src=ams&dst=mia&range=2h');
      const mhist = mmodel.forward.protocols.find((p) => p.protocol === 'tcp');
      const noDataIdx = mhist.windows.findIndex((p) => !p.stale && p.sent === 0);
      check(noDataIdx >= 0, 'fixture has no non-stale no-data Window');
      await openGraph(page, '/pair?src=ams&dst=mia&range=2h', '#graph-forward-tcp');
      await hoverIndex(page, noDataIdx);
      const nt = await waitTooltip(page, mhist.windows[noDataIdx].window_start);
      check(nt.state === 'no-data' && /No Pings measured/.test(nt.stateText), `no-data state: ${JSON.stringify(nt)}`);
      check(nt.attrsTip.p50 === '\u2013' && nt.attrsTip.sent === '\u2013' && nt.attrsTip.loss === '\u2013', `no-data invented values: ${JSON.stringify(nt.attrsTip)}`);
      const nMarker = await page.evaluate(() => {
        const c = document.querySelector('.graph-viewer:target circle.point-marker[data-series="p50"]');
        return !!c && c.style.display !== 'none' && getComputedStyle(c).display !== 'none';
      });
      check(!nMarker, 'no-data Window drew a p50 marker');
    } catch (e) { check(false, `desktop no-data/all-lost hover: ${String(e.message).split('\n')[0]}`); }

    try {
      // STAMP full metrics: Forward/Reverse/unknown loss, far-Probe receipt,
      // changes/absolute status; same metrics on the delay-change chart.
      const smodel = await apiPair(page, '/api/pair?src=ams&dst=fra&protocol=stamp&range=2h');
      const shist = smodel.forward.protocols.find((p) => p.protocol === 'stamp');
      const lossyIdx = shist.windows.map((p, i) => ({ p, i })).filter((x) => {
        const l = x.p.loss_directions;
        return l && l.forward + l.reverse + l.unknown > 0;
      }).pop()?.i;
      check(lossyIdx != null, 'fixture STAMP has no lossy Window');
      const sp = shist.windows[lossyIdx];
      await openGraph(page, '/pair?src=ams&dst=fra&protocol=stamp&range=2h', '#graph-forward-stamp');
      await hoverIndex(page, lossyIdx);
      const st = await waitTooltip(page, sp.window_start);
      check(st.state === 'ok', `STAMP state: ${JSON.stringify(st)}`);
      check(st.attrsTip['stamp-forward-loss'] === '2 (3.3%)', `STAMP forward loss: ${st.attrsTip['stamp-forward-loss']}`);
      check(st.attrsTip['stamp-reverse-loss'] === '2 (3.3%)', `STAMP reverse loss: ${st.attrsTip['stamp-reverse-loss']}`);
      check(st.attrsTip['stamp-unknown-loss'] === '2 (3.3%)', `STAMP unknown loss: ${st.attrsTip['stamp-unknown-loss']}`);
      check(st.rows['Forward loss ams \u2192 fra (request lost)'] === '2 (3.3%)', `STAMP forward row: ${JSON.stringify(st.rows)}`);
      check(st.rows['Reverse loss fra \u2192 ams (reply lost)'] === '2 (3.3%)', `STAMP reverse row: ${JSON.stringify(st.rows)}`);
      check(st.attrsTip['stamp-reflected'] === '58 of 60 (at least)', `STAMP receipt: ${st.attrsTip['stamp-reflected']}`);
      check(st.rows['Far Probe fra received'] === '58 of 60 (at least)', `STAMP receipt row: ${JSON.stringify(st.rows)}`);
      check(st.rows['Loss (request or reply)'] === '6 lost (10.0%)', `STAMP total loss qualifier: ${JSON.stringify(st.rows)}`);
      check(st.attrsTip['stamp-absolute'] && (st.attrsTip['stamp-absolute'].includes('withheld') || st.attrsTip['stamp-absolute'].includes('Forward')), `STAMP absolute: ${st.attrsTip['stamp-absolute']}`);
      const smarker = await page.evaluate(() => {
        const c = document.querySelector('.graph-viewer:target circle.point-marker[data-series="p50"]');
        return !!c && c.style.display !== 'none' && getComputedStyle(c).display !== 'none';
      });
      check(smarker, 'STAMP measured Window drew no p50 marker');
      // Delay-change chart exposes the same full metrics and its own markers.
      await openGraph(page, '/pair?src=ams&dst=fra&protocol=stamp&range=2h', '#graph-forward-stamp-delay');
      await hoverIndex(page, lossyIdx);
      const st2 = await waitTooltip(page, sp.window_start);
      check(st2.attrsTip['stamp-forward-loss'] === '2 (3.3%)' && st2.attrsTip['stamp-reflected'] === '58 of 60 (at least)', `delay-chart metrics: ${JSON.stringify(st2.attrsTip)}`);
      const sm2 = await page.evaluate((idx) => {
        const dlg = document.querySelector('.graph-viewer:target');
        const shown = (series) => {
          const c = dlg.querySelector(`circle.point-marker[data-series="${series}"]`);
          return !!c && c.style.display !== 'none' && getComputedStyle(c).display !== 'none';
        };
        return { p50: shown('p50'), forward: shown('forward'), reverse: shown('reverse') };
      }, lossyIdx);
      check(!sm2.p50, 'delay-change chart drew a p50 marker series');
      const owKnown = sp.one_way != null;
      if (owKnown && sp.one_way.forward_change_ms != null) check(sm2.forward, 'delay-change chart missing forward marker');
      if (owKnown && sp.one_way.reverse_change_ms != null) check(sm2.reverse, 'delay-change chart missing reverse marker');
    } catch (e) { check(false, `desktop STAMP hover: ${String(e.message).split('\n')[0]}`); }

    // Tooltip edge branches via a mocked API response: missing Baseline/p50,
    // no one-way Baseline yet/direction readings, accepted absolute one-way
    // with its clock-error caveat, and STAMP all-lost directional counts.
    try {
      const baseModel = await apiPair(page, '/api/pair?src=ams&dst=fra&range=2h');
      const tcpHist = baseModel.forward.protocols.find((p) => p.protocol === 'tcp');
      const stampHist = baseModel.forward.protocols.find((p) => p.protocol === 'stamp');
      const tcpTs = tcpHist.windows[tcpHist.windows.length - 1].window_start;
      const stampTs = stampHist.windows[stampHist.windows.length - 1].window_start;
      let mockCase = '';
      const apiRoute = (url) => url.pathname === '/api/pair';
      await page.route(apiRoute, async (route) => {
        const resp = await route.fetch();
        const json = await resp.json();
        const newest = (dir, proto) => {
          const p = json[dir].protocols.find((x) => x.protocol === proto);
          return p ? { p, w: p.windows[p.windows.length - 1] } : null;
        };
        if (mockCase === 'missing-baseline') {
          const { p, w } = newest('forward', 'tcp');
          p.baseline_ms = null;
          w.p50_ms = 25.0;
        } else if (mockCase === 'p50-missing') {
          const { p, w } = newest('forward', 'tcp');
          p.baseline_ms = 24.0;
          w.p50_ms = null;
        } else if (mockCase === 'stamp-no-baseline-yet') {
          const { w } = newest('forward', 'stamp');
          w.one_way = { forward_change_ms: null, reverse_change_ms: null };
        } else if (mockCase === 'stamp-no-directions') {
          const { w } = newest('forward', 'stamp');
          w.one_way = null;
          w.one_way_absolute = null;
        } else if (mockCase === 'stamp-accepted-absolute') {
          const { w } = newest('forward', 'stamp');
          w.one_way_absolute = { forward_ms: 15.1, reverse_ms: 15.2 };
        } else if (mockCase === 'stamp-all-lost') {
          const { w } = newest('forward', 'stamp');
          w.answered = 0;
          w.p50_ms = null;
          w.loss_pct = 100.0;
          w.reflected = null;
          w.loss_directions = { forward: 2, reverse: 4, unknown: 54 };
          w.one_way = null;
          w.one_way_absolute = null;
        }
        await route.fulfill({ response: resp, contentType: 'application/json', body: JSON.stringify(json) });
      });
      const hovered = async (which, hash, ts) => {
        await openGraph(page, '/pair?src=ams&dst=fra' + (which === 'stamp' ? '&protocol=stamp' : '') + '&range=2h&mock=' + mockCase, hash);
        await hoverIndex(page, tcpHist.windows.length - 1);
        return waitTooltip(page, ts);
      };
      mockCase = 'missing-baseline';
      let mt = await hovered('tcp', '#graph-forward-tcp', tcpTs);
      check(mt.state === 'ok' && mt.attrsTip.p50 === '25.0 ms' && mt.attrsTip.baseline === 'not available' && mt.attrsTip.drift === '\u2013', `missing Baseline tooltip: ${JSON.stringify(mt.attrsTip)}`);
      check(await page.evaluate(() => {
        const c = document.querySelector('.graph-viewer:target circle.point-marker[data-series="p50"]');
        return !!c && c.style.display !== 'none' && getComputedStyle(c).display !== 'none';
      }), 'p50 marker missing when Baseline is unavailable');
      mockCase = 'p50-missing';
      mt = await hovered('tcp', '#graph-forward-tcp', tcpTs);
      check(mt.state === 'ok' && mt.attrsTip.p50 === '\u2013' && mt.attrsTip.drift === '\u2013' && mt.attrsTip.sent === '60' && mt.attrsTip.answered === '50' && mt.attrsTip.loss === '10 lost (16.7%)', `missing p50 tooltip: ${JSON.stringify(mt.attrsTip)}`);
      check(await page.evaluate(() => {
        const c = document.querySelector('.graph-viewer:target circle.point-marker[data-series="p50"]');
        return !c || c.style.display === 'none' || getComputedStyle(c).display === 'none';
      }), 'p50 marker drawn when p50 is missing');
      mockCase = 'stamp-no-baseline-yet';
      mt = await hovered('stamp', '#graph-forward-stamp', stampTs);
      check(mt.attrsTip['stamp-forward-change'] === '\u2013' + ' (no Baseline yet)' && mt.attrsTip['stamp-reverse-change'] === '\u2013' + ' (no Baseline yet)', `STAMP no Baseline yet: ${JSON.stringify(mt.attrsTip)}`);
      mockCase = 'stamp-no-directions';
      mt = await hovered('stamp', '#graph-forward-stamp', stampTs);
      check(mt.attrsTip['stamp-forward-change'] === '\u2013' + ' (no direction readings)' && mt.attrsTip['stamp-reverse-change'] === '\u2013' + ' (no direction readings)' && mt.attrsTip['stamp-absolute'] === '\u2013' + ' (no direction readings)', `STAMP no direction readings: ${JSON.stringify(mt.attrsTip)}`);
      check(await page.evaluate(() => {
        const dlg = document.querySelector('.graph-viewer:target');
        return ['forward', 'reverse'].every((series) => {
          const c = dlg.querySelector(`circle.point-marker[data-series="${series}"]`);
          return !c || c.style.display === 'none' || getComputedStyle(c).display === 'none';
        });
      }), 'delay-change marker drawn without direction readings');
      mockCase = 'stamp-accepted-absolute';
      mt = await hovered('stamp', '#graph-forward-stamp', stampTs);
      check(mt.attrsTip['stamp-absolute'] === 'Forward 15.1 ms; Reverse 15.2 ms (see clock error above)', `STAMP accepted absolute: ${mt.attrsTip['stamp-absolute']}`);
      mockCase = 'stamp-all-lost';
      mt = await hovered('stamp', '#graph-forward-stamp', stampTs);
      check(mt.state === 'all-lost' && mt.attrsTip.p50 === 'no answers' && mt.attrsTip.loss === '60 lost (100.0%)', `STAMP all-lost tooltip: ${JSON.stringify(mt.attrsTip)}`);
      check(mt.attrsTip['stamp-forward-loss'] === '2 (3.3%)' && mt.attrsTip['stamp-reverse-loss'] === '4 (6.7%)' && mt.attrsTip['stamp-unknown-loss'] === '54 (90.0%)', `STAMP all-lost split: ${JSON.stringify(mt.attrsTip)}`);
      check(mt.attrsTip['stamp-reflected'] === 'Not reported (no reply came back to say)', `STAMP all-lost receipt: ${mt.attrsTip['stamp-reflected']}`);
      await page.unroute(apiRoute);
    } catch (e) { check(false, `tooltip edge branches: ${String(e.message).split('\n')[0]}`); }

    // Persistent enlarged dialog across live refresh, reload and range change.
    try {
      const refreshRoute = (url) => url.pathname === '/pair';
      await page.route(refreshRoute, async (route) => {
        const resp = await route.fetch();
        let body = await resp.text();
        body = body.replace(/<meta name="pingmesh-refresh" content="\d+">/, '<meta name="pingmesh-refresh" content="1">');
        await route.fulfill({ response: resp, body });
      });
      await page.goto(base + '/pair?src=ams&dst=fra&range=24h', { waitUntil: 'load' });
      const meta = await page.evaluate(() => ({
        http: !!document.querySelector('meta[http-equiv="refresh"]'),
        named: document.querySelector('meta[name="pingmesh-refresh"]')?.getAttribute('content') || null,
      }));
      check(!meta.http && meta.named === '1', `live Pair refresh meta: ${JSON.stringify(meta)}`);
      const rawPairHtml = await page.evaluate(async () => (await fetch(location.pathname + location.search)).text());
      check(/<noscript><meta http-equiv="refresh" content="\d+"><\/noscript>/.test(rawPairHtml), 'live Pair page lacks a no-script meta refresh fallback');
      // A live reload preserves the selected category (in the hash) and its focus.
      await page.evaluate(() => { window.__tabMarker = 7; });
      await page.locator('#tab-history').click();
      await page.waitForFunction(() => window.__tabMarker === undefined, null, { timeout: 5000 });
      await page.waitForFunction(() => document.querySelector('.pair-tabs [role=tab][aria-selected=true]')?.dataset.tab === 'history' && document.activeElement?.id === 'tab-history' && location.hash === '#history', null, { timeout: 5000 });
      check(page.url().endsWith('#history'), `tab selection not preserved across live reload: ${page.url()}`);
      check(await page.evaluate(() => document.activeElement?.id === 'tab-history'), 'live reload lost focus on the selected tab');
      await page.goto(base + '/pair?src=ams&dst=fra&range=24h', { waitUntil: 'load' });
      await page.waitForFunction(() => document.querySelector('meta[name="pingmesh-refresh"]')?.getAttribute('content') === '1', null, { timeout: 5000 });
      await page.locator('#tab-graphs').click();
      await page.locator('#panel-graphs a.chart-zoom[href="#graph-forward-tcp"]').click();
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      await page.waitForTimeout(120);
      await page.evaluate(() => { window.__pmMarker = 42; });
      const rangeLink = page.locator('.graph-viewer:target nav[aria-label="Enlarged graph history range"] a[aria-current]');
      await rangeLink.focus();
      const activeBefore = await page.evaluate(() => document.activeElement?.textContent.trim());
      await page.waitForTimeout(1700);
      const afterWait = await page.evaluate(() => ({
        marker: window.__pmMarker,
        open: !!document.querySelector('.graph-viewer:target'),
        active: document.activeElement?.textContent.trim(),
        hash: location.hash,
        url: location.href,
      }));
      check(afterWait.marker === 42 && afterWait.open, `live refresh closed/changed the open graph: ${JSON.stringify(afterWait)}`);
      check(afterWait.active === activeBefore && afterWait.hash === '#graph-forward-tcp', `live refresh lost focus/hash: ${JSON.stringify(afterWait)}`);
      // A hard reload (shareable deep link) reopens the same graph and focus.
      await page.reload({ waitUntil: 'load' });
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      await page.waitForTimeout(150);
      check(page.url().includes('range=24h') && page.url().includes('#graph-forward-tcp'), `reload lost graph URL: ${page.url()}`);
      check(await page.evaluate(() => !!document.activeElement?.closest('.graph-viewer:target')), 'reload lost focus from the enlarged dialog');
      // In-modal range change keeps the graph open and focus on the range control.
      await Promise.all([
        page.waitForNavigation({ waitUntil: 'load' }),
        page.locator('.graph-viewer:target nav[aria-label="Enlarged graph history range"] a').first().click(),
      ]);
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      await page.waitForTimeout(120);
      check(page.url().includes('range=2h') && page.url().includes('#graph-forward-tcp'), `range change lost state: ${page.url()}`);
      check(await page.locator('.graph-viewer:target').isVisible(), 'range change closed enlarged graph');
      check(await page.evaluate(() => !!document.activeElement?.closest('nav[aria-label="Enlarged graph history range"]')), 'range change did not restore focus to range control');
      // Closing resumes the suspended refresh (1 s in this route).
      await page.keyboard.press('Escape');
      await page.waitForTimeout(120);
      await page.evaluate(() => { window.__pmMarker = 99; });
      await page.waitForFunction(() => window.__pmMarker === undefined, null, { timeout: 5000 }).catch(() => {});
      check(await page.evaluate(() => window.__pmMarker === undefined), 'live refresh did not resume after closing the graph');
      await page.unroute(refreshRoute);
      // Archived reload keeps window= and the enlarged graph open/focused.
      const amodel = await apiPair(page, '/api/pair?src=ams&dst=fra&range=2h');
      const ato = amodel.history.to;
      await page.goto(`${base}/pair?src=ams&dst=fra&range=2h&window=${ato - 60}#graph-forward-tcp`, { waitUntil: 'load' });
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      await page.reload({ waitUntil: 'load' });
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      await page.waitForTimeout(150);
      check(page.url().includes(`window=${ato - 60}`) && page.url().includes('#graph-forward-tcp'), `archived reload lost context: ${page.url()}`);
      check(await page.evaluate(() => !!document.activeElement?.closest('.graph-viewer:target')), 'archived reload lost focus');
      check(await page.evaluate(() => !document.querySelector('meta[http-equiv="refresh"], meta[name="pingmesh-refresh"]')), 'archived page carries a refresh');
    } catch (e) { check(false, `desktop persistence: ${String(e.message).split('\n')[0]}`); }

    // Archived Left/Right Window navigation, boundaries, history and guards.
    try {
      const model = await apiPair(page, '/api/pair?src=ams&dst=fra&range=24h');
      const to = model.history.to;
      const oldest = to - (90 * 24 * 60 - 4) * 60;
      await page.goto(`${base}/pair?src=ams&dst=fra&range=24h&window=${to - 60}#graph-forward-tcp`, { waitUntil: 'load' });
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      await page.waitForTimeout(120);
      check(await page.evaluate(() => document.querySelector('.graph-viewer:target .graph-close') === document.activeElement), 'archive deep link did not focus close');
      check(await page.evaluate(() => {
        const d = document.querySelector('.graph-viewer:target');
        const desc = document.getElementById(d.getAttribute('aria-describedby') || '');
        return d.getAttribute('role') === 'dialog' && d.getAttribute('aria-modal') === 'true' && !!desc && desc.textContent.includes('Window') && /UTC/.test(desc.textContent);
      }), 'archived enlarged dialog lacks its accessible Window description');
      await Promise.all([
        page.waitForURL((u) => u.searchParams.get('window') === String(to - 120)),
        page.keyboard.press('ArrowLeft'),
      ]);
      await page.waitForTimeout(120);
      let nav = await page.evaluate(() => ({
        hash: location.hash, window: new URLSearchParams(location.search).get('window'),
        range: new URLSearchParams(location.search).get('range'),
        family: new URLSearchParams(location.search).get('family'),
        protocol: new URLSearchParams(location.search).get('protocol'),
        open: !!document.querySelector('.graph-viewer:target'),
        graphs: !document.querySelector('#panel-graphs')?.hidden,
        focusInside: !!document.activeElement?.closest('.graph-viewer:target'),
        tipHidden: !document.querySelector('.chart-tip') || document.querySelector('.chart-tip').hidden,
      }));
      check(nav.open && nav.graphs && nav.hash === '#graph-forward-tcp' && nav.focusInside && nav.tipHidden, `ArrowLeft lost context: ${JSON.stringify(nav)}`);
      check(nav.range === '24h' && nav.family === 'ipv4' && nav.protocol === 'tcp', `ArrowLeft lost query context: ${JSON.stringify(nav)}`);
      await Promise.all([
        page.waitForURL((u) => u.searchParams.get('window') === String(to - 60)),
        page.keyboard.press('ArrowRight'),
      ]);
      await page.waitForTimeout(80);
      await Promise.all([
        page.waitForURL((u) => u.searchParams.get('window') === String(to)),
        page.keyboard.press('ArrowRight'),
      ]);
      await page.waitForTimeout(120);
      const urlAtNewest = page.url();
      await page.keyboard.press('ArrowRight');
      await page.waitForTimeout(220);
      check(page.url() === urlAtNewest && await page.locator('.graph-viewer:target').isVisible(), 'Right at newest archive boundary changed the URL/context');
      check(await page.evaluate(() => document.querySelector('.graph-viewer:target .graph-step.newer')?.getAttribute('aria-disabled') === 'true'), 'newest archive boundary is not marked');
      // Oldest retention boundary: Left does nothing, never wraps.
      await page.goto(`${base}/pair?src=ams&dst=fra&range=2h&window=${oldest}#graph-forward-tcp`, { waitUntil: 'load' });
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      const urlAtOldest = page.url();
      await page.keyboard.press('ArrowLeft');
      await page.waitForTimeout(220);
      check(page.url() === urlAtOldest && await page.locator('.graph-viewer:target').isVisible(), 'Left at oldest archive boundary changed the URL/context');
      check(await page.evaluate(() => document.querySelector('.graph-viewer:target .graph-step.older')?.getAttribute('aria-disabled') === 'true'), 'oldest archive boundary is not marked');
      // Reverse Pair context survives ArrowLeft/Back.
      await page.goto(`${base}/pair?src=ams&dst=fra&range=24h&window=${to - 60}#graph-reverse-tcp`, { waitUntil: 'load' });
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      await page.waitForTimeout(120);
      check(await page.evaluate(() => document.querySelector('.pair-tabs [role=tab][aria-selected=true]')?.dataset.tab === 'reverse'), 'reverse deep link not selected');
      await Promise.all([
        page.waitForURL((u) => u.searchParams.get('window') === String(to - 120)),
        page.keyboard.press('ArrowLeft'),
      ]);
      await page.waitForTimeout(120);
      check(page.url().includes('#graph-reverse-tcp') && await page.evaluate(() => !document.querySelector('#panel-reverse')?.hidden), 'ArrowLeft lost reverse Pair context');
      await page.goBack({ waitUntil: 'load' });
      await page.waitForTimeout(150);
      check(page.url().includes(`window=${to - 60}`) && page.url().includes('#graph-reverse-tcp') && await page.locator('.graph-viewer:target').isVisible(), 'browser Back did not restore previous archived Window with the graph open');
      // Stepping into a Window whose 24h range has no measurements keeps the
      // selected enlarged graph (an honest empty chart) and its navigation.
      await page.goto(`${base}/pair?src=ams&dst=fra&range=24h&window=${to - 120}#graph-forward-tcp`, { waitUntil: 'load' });
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      await Promise.all([
        page.waitForURL((u) => u.searchParams.get('window') === String(to - 180)),
        page.keyboard.press('ArrowLeft'),
      ]);
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      check(await page.locator('.graph-viewer:target').isVisible() && page.url().includes('#graph-forward-tcp'), 'archived navigation into a no-data Window closed the enlarged graph');
      check(await page.evaluate(() => document.querySelector('.graph-viewer:target .graph-window-nav') !== null), 'archived navigation controls missing in a no-data Window');
      {
        // The honest empty chart's tooltip explains Stale/no-data rather than
        // failing as unavailable.
        await hoverIndex(page, 1439);
        const pt = await waitTooltip(page, to - 180);
        check((pt.state === 'stale' || pt.state === 'no-data') && pt.stateText.length > 0, `placeholder tooltip state: ${JSON.stringify(pt)}`);
        check(pt.attrsTip.p50 === '\u2013' && pt.attrsTip.sent === '\u2013' && pt.attrsTip.loss === '\u2013', `placeholder tooltip values: ${JSON.stringify(pt.attrsTip)}`);
        const placeholderCopy = await page.evaluate(() => {
          const dlg = document.querySelector('.graph-viewer:target');
          const svg = dlg.querySelector('.chart-large svg');
          return { caption: dlg.querySelector('.chart-large .graph-caption')?.textContent || '', aria: svg.getAttribute('aria-label') || '' };
        });
        check(/no Pings measured/.test(placeholderCopy.caption) && !/0 lost/.test(placeholderCopy.caption), `placeholder caption misleading: ${placeholderCopy.caption}`);
        check(/no Pings measured/.test(placeholderCopy.aria), `placeholder aria label misleading: ${placeholderCopy.aria}`);
      }
      await Promise.all([
        page.waitForURL((u) => u.searchParams.get('window') === String(to - 120)),
        page.keyboard.press('ArrowRight'),
      ]);
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      check(page.url().includes(`window=${to - 120}`) && await page.locator('.graph-viewer:target').isVisible(), 'ArrowRight did not return from a no-data Window');
      // A STAMP delay-change placeholder also explains Stale accurately.
      await page.goto(`${base}/pair?src=ams&dst=fra&protocol=stamp&range=24h&window=${to - 180}#graph-forward-stamp-delay`, { waitUntil: 'load' });
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      await hoverIndex(page, 1439);
      const spt = await waitTooltip(page, to - 180);
      check((spt.state === 'stale' || spt.state === 'no-data') && spt.attrsTip.p50 === '\u2013' && spt.attrsTip['stamp-forward-loss'] === '\u2013', `STAMP placeholder tooltip: ${JSON.stringify(spt)}`);
      // Clicking non-focusable graph chrome does not lose ArrowLeft navigation.
      await page.goto(`${base}/pair?src=ams&dst=fra&range=24h&window=${to - 60}#graph-forward-tcp`, { waitUntil: 'load' });
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      await page.locator('.graph-viewer:target .graph-viewer-bar h3').click();
      check(await page.evaluate(() => !!document.activeElement?.closest('.graph-viewer:target')), 'clicking non-focusable graph chrome moved focus outside the dialog');
      await Promise.all([
        page.waitForURL((u) => u.searchParams.get('window') === String(to - 120)),
        page.keyboard.press('ArrowLeft'),
      ]);
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      check(page.url().includes(`window=${to - 120}`) && await page.locator('.graph-viewer:target').isVisible(), 'ArrowLeft after clicking graph chrome did not navigate');
      await page.waitForFunction(() => document.activeElement?.classList.contains('graph-step') && document.activeElement?.classList.contains('older'), null, { timeout: 5000 }).catch(() => {});
      check(await page.evaluate(() => document.activeElement?.classList.contains('graph-step') && document.activeElement?.classList.contains('older')), 'archived step navigation did not restore focus to the step control');
      // Arrow-owning ARIA widgets keep their keys.
      const urlBeforeWidgets = page.url();
      await page.evaluate(() => { const d = document.createElement('div'); d.id = 'tmp-tree'; d.setAttribute('role', 'tree'); d.tabIndex = 0; document.querySelector('.graph-viewer:target').appendChild(d); });
      await page.locator('#tmp-tree').focus();
      await page.keyboard.press('ArrowLeft');
      await page.waitForTimeout(100);
      check(page.url() === urlBeforeWidgets, 'ArrowLeft in a role=tree widget navigated');
      await page.evaluate(() => document.getElementById('tmp-tree')?.remove());
      await page.goto(`${base}/pair?src=ams&dst=fra&range=24h&window=${to - 60}#graph-forward-tcp`, { waitUntil: 'load' });
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      // Modifier combos are ignored.
      const urlBeforeMods = page.url();
      for (const combo of ['Shift+ArrowLeft', 'Control+ArrowLeft', 'Alt+Shift+ArrowLeft', 'Meta+Shift+ArrowLeft']) {
        await page.keyboard.press(combo);
        await page.waitForTimeout(80);
        check(page.url() === urlBeforeMods && await page.locator('.graph-viewer:target').isVisible(), `modifier combo ${combo} navigated`);
      }
      // Controls and editable fields keep their arrow keys.
      await page.evaluate(() => {
        const dlg = document.querySelector('.graph-viewer:target');
        const input = document.createElement('input'); input.id = 'tmp-text'; dlg.appendChild(input);
        const range = document.createElement('input'); range.id = 'tmp-range'; range.type = 'range'; range.min = '0'; range.max = '10'; range.value = '5'; dlg.appendChild(range);
        const ce = document.createElement('div'); ce.id = 'tmp-ce'; ce.contentEditable = 'true'; ce.textContent = 'edit'; dlg.appendChild(ce);
      });
      await page.locator('#tmp-text').focus();
      await page.keyboard.press('ArrowLeft');
      await page.waitForTimeout(100);
      check(page.url() === urlBeforeMods, 'ArrowLeft in a text input navigated');
      await page.locator('#tmp-range').focus();
      await page.keyboard.press('ArrowRight');
      await page.waitForTimeout(100);
      check(page.url() === urlBeforeMods && (await page.locator('#tmp-range').inputValue()) === '6', 'ArrowRight in a range input was hijacked');
      await page.locator('#tmp-ce').focus();
      await page.keyboard.press('ArrowLeft');
      await page.waitForTimeout(100);
      check(page.url() === urlBeforeMods, 'ArrowLeft in a contenteditable navigated');
      await page.evaluate(() => { for (const id of ['tmp-text', 'tmp-range', 'tmp-ce']) document.getElementById(id)?.remove(); });
      // Archived in-modal range change keeps window= and hash; the URL is shareable.
      await page.goto(`${base}/pair?src=ams&dst=fra&range=24h&window=${to - 60}#graph-forward-tcp`, { waitUntil: 'load' });
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      await Promise.all([
        page.waitForNavigation({ waitUntil: 'load' }),
        page.locator('.graph-viewer:target nav[aria-label="Enlarged graph history range"] a').first().click(),
      ]);
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      await page.waitForTimeout(120);
      check(page.url().includes(`window=${to - 60}`) && page.url().includes('range=2h') && page.url().includes('#graph-forward-tcp'), `archived range change lost context: ${page.url()}`);
      check(await page.locator('.graph-viewer:target').isVisible(), 'archived range change closed graph');
      const shared = page.url();
      const page2 = await ctx.newPage();
      await page2.goto(shared, { waitUntil: 'load' });
      await page2.locator('.graph-viewer:target .chart-large svg').waitFor();
      check(await page2.evaluate(() => document.querySelector('.pair-tabs [role=tab][aria-selected=true]')?.dataset.tab === 'graphs'), 'shared archived URL did not open Graphs');
      await page2.close();
      // Focus trap includes the archived Window controls.
      await page.goto(`${base}/pair?src=ams&dst=fra&range=24h&window=${to - 60}#graph-forward-tcp`, { waitUntil: 'load' });
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      const focusables = await page.locator('.graph-viewer:target').evaluate((el) => [...el.querySelectorAll('a[href], button, input, select, textarea, [tabindex]:not([tabindex="-1"])')].filter((n) => !n.disabled && n.tabIndex >= 0 && n.getClientRects().length > 0).length);
      for (let i = 0; i < focusables + 2; i++) {
        await page.keyboard.press('Tab');
        check(await page.evaluate(() => !!document.activeElement?.closest('.graph-viewer:target')), `desktop archived: Tab ${i} escaped the graph dialog`);
      }
      await page.keyboard.press('Shift+Tab');
      check(await page.evaluate(() => !!document.activeElement?.closest('.graph-viewer:target')), 'desktop archived: Shift+Tab escaped the graph dialog');
      // Escape and Close do not push an extra history entry that would reopen
      // the graph on Back.
      await page.goto(`${base}/pair?src=ams&dst=fra&range=24h&window=${to - 60}#graph-forward-tcp`, { waitUntil: 'load' });
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      const historyBeforeClose = await page.evaluate(() => history.length);
      await page.keyboard.press('Escape');
      await page.waitForTimeout(80);
      check(!(await page.locator('.graph-viewer:target').count()) && await page.evaluate(() => history.length) === historyBeforeClose, 'Escape added a graph history entry');
      await page.locator('a.chart-zoom[href="#graph-forward-tcp"]').click();
      await page.locator('.graph-viewer:target .chart-large svg').waitFor();
      const historyBeforeButton = await page.evaluate(() => history.length);
      await page.locator('.graph-viewer:target .graph-close').click();
      await page.waitForTimeout(80);
      check(!(await page.locator('.graph-viewer:target').count()) && await page.evaluate(() => history.length) === historyBeforeButton, 'Close added a graph history entry');
    } catch (e) { check(false, `desktop archive keyboard: ${String(e.message).split('\n')[0]}`); }

    // Tooltip stays inside a small viewport at the right edge.
    try {
      await page.setViewportSize({ width: 600, height: 480 });
      const model = await apiPair(page, '/api/pair?src=ams&dst=fra&range=2h');
      const hist = model.forward.protocols.find((p) => p.protocol === 'tcp');
      await openGraph(page, '/pair?src=ams&dst=fra&range=2h', '#graph-forward-tcp');
      await hoverIndex(page, hist.windows.length - 1);
      const smallTip = await waitTooltip(page, hist.windows[hist.windows.length - 1].window_start);
      check(smallTip.rect.left >= 0 && smallTip.rect.top >= 0 && smallTip.rect.right <= 600 && smallTip.rect.bottom <= 480, `small-viewport tooltip outside viewport ${JSON.stringify(smallTip.rect)}`);
    } catch (e) { check(false, `small-viewport hover: ${String(e.message).split('\n')[0]}`); }
    // The taller STAMP tooltip still fits a short/landscape viewport.
    try {
      for (const vp of [{ width: 600, height: 300 }, { width: 640, height: 260 }, { width: 320, height: 480 }]) {
        await page.setViewportSize(vp);
        const smodel = await apiPair(page, '/api/pair?src=ams&dst=fra&protocol=stamp&range=2h');
        const shist = smodel.forward.protocols.find((p) => p.protocol === 'stamp');
        const idx = shist.windows.length - 1;
        await openGraph(page, '/pair?src=ams&dst=fra&protocol=stamp&range=2h', '#graph-forward-stamp');
        await hoverIndex(page, idx);
        const st = await waitTooltip(page, shist.windows[idx].window_start);
        check(st.rect.left >= 0 && st.rect.top >= 0 && st.rect.right <= vp.width && st.rect.bottom <= vp.height, `STAMP tooltip outside ${vp.width}x${vp.height}: ${JSON.stringify(st.rect)}`);
        const fitTip = await page.evaluate(() => {
          const t = document.querySelector('.chart-tip');
          return { fits: t.scrollHeight <= t.clientHeight + 1, pe: getComputedStyle(t).pointerEvents };
        });
        check(fitTip.fits, `STAMP tooltip clips metrics at ${vp.width}x${vp.height}`);
        check(fitTip.pe === 'none', `tooltip changed pointer-events contract: ${fitTip.pe}`);
      }
    } catch (e) { check(false, `small-viewport STAMP hover: ${String(e.message).split('\n')[0]}`); }
    await ctx.close();
  }
  // The Primary's Probes page: a real browser form POST passes the same-origin guard, creates a
  // 24-hour manual Silence and shows the lift form; then lifting it succeeds too.
  {
    const ctx = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true });
    const page = await ctx.newPage();
    await page.goto(base + '/probes', { waitUntil: 'load' });
    const what = await page.evaluate(() => ({
      create: document.querySelectorAll('form[action="/silence"]').length,
      hasReason: !!document.querySelector('#silence-ams input[name="reason"]'),
      required: document.querySelector('#silence-ams input[name="reason"]')?.required ?? false,
      maxlength: document.querySelector('#silence-ams input[name="reason"]')?.maxLength ?? 0,
    }));
    check(what.create > 0, '/probes (Primary): no Silence create form');
    check(what.hasReason && what.required && what.maxlength === 200, `/probes (Primary): bad reason field ${JSON.stringify(what)}`);
    await page.locator('#silence-ams input[name="reason"]').fill('planned work');
    await Promise.all([
      page.waitForNavigation({ waitUntil: 'load' }),
      page.locator('#silence-ams form[action="/silence"] button[type="submit"]').click(),
    ]);
    const after = await page.evaluate(() => ({
      text: document.querySelector('main')?.innerText || '',
      lift: document.querySelectorAll('#silence-ams form[action="/silence/lift"]').length,
      create: document.querySelectorAll('#silence-ams form[action="/silence"]').length,
    }));
    check(after.text.includes('Silenced until') && after.text.includes('planned work'), '/probes (Primary): the Silence is not shown after submitting');
    check(after.lift === 1 && after.create === 0, `/probes (Primary): lift form missing or create form still present (${JSON.stringify(after)})`);
    await Promise.all([
      page.waitForNavigation({ waitUntil: 'load' }),
      page.locator('#silence-ams form[action="/silence/lift"] button[type="submit"]').click(),
    ]);
    const lifted = await page.evaluate(() => ({
      text: document.querySelector('main')?.innerText || '',
      create: document.querySelectorAll('#silence-ams form[action="/silence"]').length,
    }));
    check(!lifted.text.includes('planned work') && lifted.create === 1, '/probes (Primary): the lift did not restore the create form');
    await ctx.close();
  }
  // The Primary's Probes page can clear one exact stored automatic operation Silence.
  {
    const ctx = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true });
    const page = await ctx.newPage();
    await page.goto(base + '/probes', { waitUntil: 'load' });
    const auto = await page.evaluate(() => {
      const form = document.querySelector('#silence-mia form[action="/silence/clear"]');
      const id = form?.querySelector('input[name="id"]')?.value || '';
      return {
        count: document.querySelectorAll('#silence-mia form[action="/silence/clear"]').length,
        id,
        button: form?.querySelector('button[type="submit"]')?.innerText.trim() || '',
        text: document.querySelector('#silence-mia')?.innerText || '',
      };
    });
    check(auto.count === 1 && auto.id.startsWith('upgrade:mia:'), `/probes (Primary): automatic clear form missing or wrong id ${JSON.stringify(auto)}`);
    check(auto.text.includes('Also silenced automatically') && auto.text.includes('being upgraded'), `/probes (Primary): automatic Silence not shown ${JSON.stringify(auto)}`);
    check(auto.text.includes('Operation finished') && auto.text.includes('waiting for two complete post-finish Windows or the release cap'), `/probes (Primary): automatic Silence state/lease age not shown ${JSON.stringify(auto)}`);
    check(auto.button.includes('Clear stale upgrade Silence'), `/probes (Primary): wrong automatic clear label ${JSON.stringify(auto)}`);
    if (auto.count === 1) {
      await Promise.all([
        page.waitForNavigation({ waitUntil: 'load' }),
        page.locator('#silence-mia form[action="/silence/clear"] button[type="submit"]').click(),
      ]);
      const cleared = await page.evaluate(() => ({
        clear: document.querySelectorAll('#silence-mia form[action="/silence/clear"]').length,
        silence: document.querySelector('#silence-mia')?.innerText || '',
        text: document.querySelector('main')?.innerText || '',
      }));
      check(cleared.clear === 0 && !cleared.silence.includes('Also silenced automatically') && !cleared.text.includes('being upgraded'), `/probes (Primary): automatic Silence not cleared ${JSON.stringify(cleared)}`);
      check(cleared.text.includes('Silence 24 h'), '/probes (Primary): create form lost after clearing automatic Silence');
    }
    await ctx.close();
  }
  await browser.close();
  if (failures.length) { console.log(failures.join('\n')); process.exit(1); }
  console.log('browser checks passed');
})().catch((e) => { console.error(e); process.exit(2); });
