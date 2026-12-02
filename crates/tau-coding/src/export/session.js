(() => {
  'use strict';
  const byId = (id) => document.getElementById(id);
  const panels = [...document.querySelectorAll('main > section[data-panel]')];
  const links = [...document.querySelectorAll('nav a[data-panel-link]')];
  function showPanel() {
    const panel = panels.find((item) => location.hash === `#${item.id}` ||
      [...item.querySelectorAll('[id]')].some((target) => location.hash === `#${target.id}`)) || panels[0];
    for (const item of panels) item.hidden = item !== panel;
    for (const link of links) {
      if (link.hash === `#${panel.id}`) link.setAttribute('aria-current', 'page');
      else link.removeAttribute('aria-current');
    }
  }
  const appearance = byId('appearance');
  appearance.addEventListener('change', () => {
    if (appearance.value === 'auto') delete document.documentElement.dataset.theme;
    else document.documentElement.dataset.theme = appearance.value;
  });
  const groups = ['tool', 'event'];
  const search = byId('search');
  const rows = [...document.querySelectorAll('[data-row]')];
  function filter() {
    const terms = search.value.toLowerCase().trim().split(/\s+/);
    const visible = Object.fromEntries(groups.map((group) => [group, byId(`show-${group}`).checked]));
    for (const row of rows) {
      const value = row.textContent.toLowerCase();
      row.hidden = visible[row.dataset.row] === false || terms.some((term) => !value.includes(term));
    }
    for (const group of groups) {
      for (const detail of document.querySelectorAll(`[data-fold="${group}"]`)) detail.hidden = !visible[group];
    }
    for (const panel of panels) {
      const empty = panel.querySelector('[data-empty]');
      if (empty) empty.hidden = [...panel.querySelectorAll('[data-row]')].some((row) => !row.hidden);
    }
  }
  search.addEventListener('input', filter);
  for (const group of groups) byId(`show-${group}`).addEventListener('change', filter);
  for (const [id, open] of [['expand', true], ['collapse', false]]) {
    byId(id).addEventListener('click', () => {
      for (const panel of panels) {
        if (!panel.hidden) for (const detail of panel.querySelectorAll('details')) detail.open = open;
      }
    });
  }
  addEventListener('hashchange', showPanel);
  filter();
  showPanel();
  byId('controls').hidden = false;
})();
