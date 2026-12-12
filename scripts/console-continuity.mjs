// Runs inside the demo E2E harness. Hold real GET responses until a later interaction completes.
export async function checkContinuity({ cdp, report, load, waitFor, shot, viewport, demo, word }) {
  const check = (name, ok) => report(`[continuity] ${name}`, Boolean(ok));
  const run = (fn, ...args) => cdp.eval(`(${fn})(${args.map((a) => JSON.stringify(a)).join(",")})`);
  const gate = async (path, param, value) => run((path, param, value) => {
    delete window.releaseResponse;
    const fetch = window.fetch;
    window.fetch = async (...args) => {
      const u = new URL(args[0], location.href);
      if (u.pathname !== path || u.searchParams.get(param) !== value) return fetch(...args);
      window.fetch = fetch;
      const r = await fetch(...args);
      await new Promise((resolve) => { window.releaseResponse = resolve; });
      return r;
    };
  }, path, param, value);
  await viewport(1480, 920);
  await load(`${demo}&view=search`);
  await waitFor(`document.querySelector('#s-index').dataset.state === 'ready' && !!document.querySelector('.hrow')`);
  await gate('/v1/search', 'q', word);
  await run((q) => { document.querySelector('#s-q').value = q; window.pending = runFts(); }, word);
  await waitFor('!!window.releaseResponse');
  check('clear supersedes an outstanding search', await run(async () => {
    const input = document.querySelector('#s-q');
    input.value = '';
    input.form.requestSubmit();
    window.releaseResponse();
    await window.pending;
    return !document.querySelector('.sgroup') && !document.querySelector('#s-home').hidden && !new URL(location).searchParams.has('sq');
  }));
  await run(async () => { document.querySelector('#s-q').value = ''; await runFts(); });
  check('a refresh keeps keyboard focus on the same recent session', await run(() => {
    const row = document.querySelector('#h-sessions .hrow');
    row.focus();
    renderHome();
    return document.activeElement === row;
  }));
  await run(async () => { document.querySelector('#s-q').value = 'noresultxxxyyyzzz'; await runFts(); });
  check('zero results have one empty state', await cdp.eval(`!!document.querySelector('#s-results .empty') && document.querySelector('#s-home').hidden`));
  await shot('search-none.png');

  check('switching tabs during debounce keeps the typed query', await run(async (word) => {
    const input = document.querySelector('#s-q');
    input.value = word;
    input.dispatchEvent(new Event('input', {bubbles:true}));
    showView('sessions', true);
    showView('search', true);
    return input.value === word && getp('sq') === word && !document.querySelector('#s-results .empty');
  }, word));
  await viewport(320, 700, true);
  await run(async () => {
    document.querySelector('#s-q').value = '';
    rememberSearch('x'.repeat(300), 'h:claude');
    await runFts();
  });
  await shot('recent-narrow.png');
  check('long recent searches fit at 320px and replay without truncation', await run(() => {
    const chip = document.querySelector('#h-recent [data-example]');
    const fits = chip.getBoundingClientRect().right <= innerWidth && chip.title.includes(chip.dataset.example);
    chip.click();
    const ok = fits && document.querySelector('#s-q').value === 'x'.repeat(300) && document.querySelector('#s-f').value === 'h:claude';
    localStorage.removeItem(RECENT_KEY);
    return ok;
  }));
  await viewport(1480, 920);
  await load(`${demo}&view=usage&group=dir`);
  await waitFor(`!!document.querySelector('#u-table [data-expand="/w/alpha"]')`);
  await gate('/v1/usage', 'under', '/w/alpha');
  await run(() => { window.pending = toggleDir('/w/alpha'); });
  await waitFor('!!window.releaseResponse');
  const centerTable = () => run(() => document.querySelector('#u-table').scrollIntoView({block:'center'}));
  await centerTable();
  await shot('usage-wait.png');
  check('pending expansion exposes loading and can be collapsed', await cdp.eval(`document.querySelector('[data-expand="/w/alpha"]').getAttribute('aria-busy') === 'true'`));
  check('collapse and reopen supersede a pending expansion', await run(async () => {
    const path = '/w/alpha', toggle = () => document.querySelector('[data-expand="/w/alpha"]');
    await toggleDir(path);
    const collapsed = toggle().getAttribute('aria-expanded') === 'false' && !document.querySelector('#u-table tr[data-depth="1"]');
    await toggleDir(path);
    window.releaseResponse();
    await window.pending;
    return collapsed && toggle().getAttribute('aria-expanded') === 'true' && !!document.querySelector('#u-table tr[data-depth="1"]');
  }));
  await load(`${demo}&view=usage&group=dir`);
  await waitFor(`!!document.querySelector('#u-table [data-expand="/w/alpha"]')`);
  await gate('/v1/usage', 'under', '/w/alpha');
  await run(() => { window.pending = toggleDir('/w/alpha'); });
  await waitFor('!!window.releaseResponse');
  check('a delayed directory cannot seed the next date range', await run(async () => {
    setp({range: '7d'});
    await loadUsage();
    window.releaseResponse();
    await window.pending;
    const expected = await getJson('/v1/usage', uParams(U.data.st, U.data.w, {group_by:'dir', under:'/w/alpha', depth:1}));
    await toggleDir('/w/alpha');
    const shown = [...document.querySelectorAll('#u-table tr[data-depth="1"]')];
    const ok = shown.length === expected.rows.length && expected.rows.every((r) =>
      Number(shown.find((tr) => tr.dataset.key === r.key)?.querySelector('[data-k=steps]')?.dataset.v) === r.steps);
    await toggleDir('/w/alpha');
    return U.data.st.range === '7d' && ok;
  }));
  check('sorting preserves keyboard focus', await run(() => {
    const button = document.querySelector('#u-table [data-sort="steps"]');
    button.focus(); button.click();
    return document.activeElement.dataset.sort === 'steps';
  }));

  check('a directory containing its own charges is rendered once as a leaf', await run(async () => {
    await toggleDir('/w/alpha');
    try { await toggleDir('/w/alpha/api'); } catch { return false; }
    const rows = document.querySelectorAll('#u-table [data-key="/w/alpha/api"]');
    return rows.length === 2 && !rows[1].querySelector('[data-expand]') && !!document.querySelector('[data-under="/w/alpha/api/v1"]');
  }));
  await centerTable();
  await shot('usage-expanded.png');
  await gate('/v1/usage', 'group_by', 'day');
  await run(() => { setp({group:'day',sort:null,asc:null}); window.pending = loadUsage(); });
  await waitFor('!!window.releaseResponse');
  check('sorting during a group switch keeps both tables consistent', await run(async () => {
    document.querySelector('#u-table [data-sort="steps"]').click();
    const old = U.data.st.group === 'dir' && !!document.querySelector('#u-table [data-expand]');
    window.releaseResponse();
    await window.pending;
    return old && U.data.st.group === 'day' && U.data.st.sort === 'steps' && !!document.querySelector('th[aria-sort] [data-sort="steps"]');
  }));

  await load(`${demo}&select=claude:sess-1`);
  await waitFor(`!!document.querySelector('.kid-tog') && !!document.querySelector('#thread .ev')`);
  check('unrelated stream updates keep the focused family toggle and scroll offset', await run(async () => {
    const button = document.querySelector('.kid-tog');
    button.focus();
    const list = document.querySelector('#list'), top = list.scrollTop;
    const s = sessions.get('claude:boundary');
    upsertSession({...s, title: 'updated'});
    await new Promise(requestAnimationFrame);
    return button === document.activeElement && top === list.scrollTop && list.querySelector('[data-key="claude:boundary"] .row-title').textContent === 'updated';
  }));
  check('a time tick does not replace unrelated families', await run(async () => {
    const button = document.querySelector('.kid-tog');
    const now = Date.now;
    try {
      Date.now = () => now() + 3600000;
      const s = sessions.get('claude:boundary');
      upsertSession({...s, title:'next'});
      await new Promise(requestAnimationFrame);
      return button === document.querySelector('.kid-tog') && button.isConnected;
    } finally { Date.now = now; }
  }));
  check('Enter during composition keeps the filter focused', await run(() => {
    const input = document.querySelector('#q');
    input.focus();
    input.dispatchEvent(new KeyboardEvent('keydown', {key:'Enter', bubbles:true, isComposing:true}));
    return input === document.activeElement && selected === 'claude:sess-1';
  }));
  check('Enter opens the first match even during debounce', await run(async () => {
    const q = document.querySelector('#q');
    q.focus(); q.value = 'id:boundary';
    q.dispatchEvent(new Event('input', {bubbles:true}));
    q.dispatchEvent(new KeyboardEvent('keydown', {key:'Enter', bubbles:true}));
    const r = await getJson('/v1/sessions', {q:q.value});
    for (let i = 0; i < 60 && selected !== r[0]?.key; i++) await new Promise(requestAnimationFrame);
    return r.length === 1 && selected === 'claude:boundary';
  }));
  check('history navigation restores the query and its matching rows', await run(async () => {
    history.pushState(null, '', '?'+new URLSearchParams({...Object.fromEntries(new URL(location).searchParams), q:'id:top-long'}));
    window.dispatchEvent(new PopStateEvent('popstate'));
    for (let i = 0; i < 60 && !document.querySelector('#list [data-key="claude:top-long"]'); i++) await new Promise(requestAnimationFrame);
    return document.querySelector('#q').value === 'id:top-long' && document.querySelectorAll('#list .row').length === 1 && !!document.querySelector('#list [data-key="claude:top-long"]');
  }));
  if (process.env.CONSOLE_PROFILE) {
    await load(`${demo}&select=claude:sess-1`);
    await waitFor(`!!document.querySelector('.kid-tog') && !!document.querySelector('#thread .ev')`);
    const stats = async () => {
      await cdp.send('HeapProfiler.collectGarbage');
      return { ...await cdp.send('Memory.getDOMCounters'), heap: (await cdp.send('Runtime.getHeapUsage')).usedSize };
    };
    const measure = (n) => run(async (n) => {
      const list = document.querySelector('#list'), frames = [];
      let replaced = 0, prev = await new Promise(requestAnimationFrame);
      const observer = new MutationObserver((ms) => { for (const m of ms) replaced += m.removedNodes.length; });
      observer.observe(list, {childList:true});
      for (let i = 0; i < n; i++) {
        const s = sessions.get('claude:boundary');
        upsertSession({...s, title: 'live ' + i});
        const next = await new Promise(requestAnimationFrame);
        frames.push(next - prev); prev = next;
      }
      observer.disconnect();
      frames.sort((a,b) => a-b);
      return {n, rows:list.querySelectorAll('.row').length, replaced, fps:n*1000/frames.reduce((a,b)=>a+b), p:[.5,.9,.99].map(q=>frames[Math.ceil(q*n)-1])};
    }, n);
    await run(async () => {
      const s = sessions.get('claude:boundary');
      for (let i = 0; sessions.size < LIST_LIMIT; i++) upsertSession({...s, key:'synthetic:'+i, title:'session '+i});
      await new Promise(requestAnimationFrame);
    });
    await measure(20);
    const start = await stats(), first = await measure(120), mid = await stats(), second = await measure(120), end = await stats();
    console.log(JSON.stringify({start,first,mid,second,end}));
    check('one changed root per snapshot', first.replaced === first.n && second.replaced === second.n);
    check('stable retained DOM and listeners across rounds', end.nodes === mid.nodes && end.jsEventListeners === mid.jsEventListeners);
  }
  check('no page errors', cdp.errors.length === 0);
}
