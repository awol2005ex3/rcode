'use strict';

/* layout — the two shell dividers are live splitters: drag to resize the
   sidebar / inspector, click the chevron button (or double-click the strip)
   to fold that side away. Widths and folded state live in localStorage only;
   the server knows nothing about layout. */

const LAYOUT_KEY = 'rcode.layout';
const SIDE_LIMITS = { min: 240, max: 480, def: 300 };
const INSP_LIMITS = { min: 240, max: 640, def: 340 };

const layout = {
  side: SIDE_LIMITS.def, sideFolded: false,
  insp: INSP_LIMITS.def, inspFolded: false,
};
const foldButtons = {};  // key -> chevron button, its arrow is set by applyLayout()

function clampWidth(value, lim) {
  return Math.min(lim.max, Math.max(lim.min, Math.round(value)));
}

// Project the layout state onto the CSS variables and the fold buttons. Drag,
// fold and load all funnel through here, so DOM and state cannot disagree.
function applyLayout() {
  const app = $('#app');
  app.style.setProperty('--side-w', (layout.sideFolded ? 0 : layout.side) + 'px');
  app.style.setProperty('--insp-w', (layout.inspFolded ? 0 : layout.insp) + 'px');
  app.classList.toggle('side-folded', layout.sideFolded);
  app.classList.toggle('insp-folded', layout.inspFolded);
  // chevron points where the panel edge moves next: inward when open, back
  // out once folded — the same button then works as "expand"
  const sideBtn = foldButtons.side;
  if (sideBtn) {
    sideBtn.textContent = layout.sideFolded ? '▶' : '◀';
    sideBtn.title = layout.sideFolded ? '展开侧栏' : '折叠侧栏';
  }
  const inspBtn = foldButtons.insp;
  if (inspBtn) {
    inspBtn.textContent = layout.inspFolded ? '◀' : '▶';
    inspBtn.title = layout.inspFolded ? '展开面板' : '折叠面板';
  }
}

// localStorage is user-editable and may hold junk: every field falls back to its
// default, which is why the parse sits in try/catch.
function loadLayout() {
  try {
    const saved = JSON.parse(localStorage.getItem(LAYOUT_KEY) || '{}');
    if (saved.side) layout.side = clampWidth(saved.side, SIDE_LIMITS);
    if (saved.insp) layout.insp = clampWidth(saved.insp, INSP_LIMITS);
    layout.sideFolded = !!saved.sideFolded;
    layout.inspFolded = !!saved.inspFolded;
  } catch { /* corrupt value / storage unavailable: keep defaults */ }
  applyLayout();
}

function saveLayout() {
  try {
    localStorage.setItem(LAYOUT_KEY, JSON.stringify(layout));
  } catch { /* private mode etc: layout simply won't persist */ }
}

// One splitter: drag resizes, the chevron button or a double-click folds.
// Dragging a folded splitter re-opens it at the min width, so a folded side
// is never a dead end.
function bindSplitter(el, key, lim) {
  let drag = null;        // { startX, startW }
  let unfoldedAt = -1e9;  // guards the dblclick that follows unfold-by-drag

  const toggleFold = () => {
    layout[`${key}Folded`] = !layout[`${key}Folded`];
    applyLayout();
    saveLayout();
  };

  el.addEventListener('pointerdown', (e) => {
    if (e.button !== 0) return;
    e.preventDefault();
    if (layout[`${key}Folded`]) {
      unfoldedAt = performance.now();
      layout[`${key}Folded`] = false;
      layout[key] = lim.min;
      applyLayout();
    }
    drag = { startX: e.clientX, startW: layout[key] };
    el.setPointerCapture(e.pointerId);
    el.classList.add('dragging');
    document.body.classList.add('dragging');
  });
  el.addEventListener('pointermove', (e) => {
    if (!drag) return;
    const dx = e.clientX - drag.startX;
    // both edges simply follow the cursor: the sidebar's right edge sits at
    // clientX, the inspector's left edge sits at (viewport - width)
    layout[key] = clampWidth(key === 'side' ? drag.startW + dx : drag.startW - dx, lim);
    applyLayout();
  });
  const finish = () => {
    if (!drag) return;
    drag = null;
    el.classList.remove('dragging');
    document.body.classList.remove('dragging');
    saveLayout();
  };
  el.addEventListener('pointerup', finish);
  el.addEventListener('pointercancel', finish);

  el.addEventListener('dblclick', (e) => {
    if (e.target.closest('.split-btn')) return;  // button handles its own clicks
    // pointerdown just unfolded this side; don't fold it right back
    if (performance.now() - unfoldedAt < 600) return;
    toggleFold();
  });

  // always-visible chevron so folding is discoverable; swallowing pointerdown
  // keeps the strip's drag logic from firing underneath the button
  const btn = document.createElement('button');
  btn.className = 'split-btn';
  foldButtons[key] = btn;
  btn.addEventListener('pointerdown', (e) => e.stopPropagation());
  btn.addEventListener('dblclick', (e) => e.stopPropagation());
  btn.addEventListener('click', (e) => { e.stopPropagation(); toggleFold(); });
  el.appendChild(btn);
}

// Wire both splitters after loadLayout(), so saved widths are already in effect
// when the chevrons are first painted.
function bindLayout() {
  loadLayout();
  bindSplitter($('#split-left'), 'side', SIDE_LIMITS);
  bindSplitter($('#split-right'), 'insp', INSP_LIMITS);
  applyLayout();  // paint the chevron arrows now that the buttons exist
}
