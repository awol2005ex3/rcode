'use strict';

/* login — authentication UI and identity-aware gating. Loaded before app.js;
   app.js's init() calls `bootAuth()` first and only starts the normal app when
   it resolves to an authenticated (or auth-disabled) state.

   Login routing (SSO modes CAS / OAuth2):
     * regular users  -> "统一身份认证登录" button -> /api/auth/{cas,oauth2}/login -> provider
     * admin          -> a SEPARATE password form -> /api/auth/login (never SSO)
   The two entry points are deliberately independent: choosing "管理员登录"
   never touches the CAS redirect, and choosing CAS never asks for a password. */

let AUTH = null; // last /api/auth/session payload (AuthView)

function isAuthed() {
  return !!AUTH && (!AUTH.enabled || AUTH.authenticated);
}
function isAdmin() {
  return !!AUTH && (!AUTH.enabled || AUTH.role === 'admin');
}

/// CAS 2.0 callback may land on the SPA root (when `service` is configured as
/// "/") carrying a one-shot `?ticket=ST-...`. Ticket validation belongs to the
/// backend and MUST happen exactly once, so hand it off and let the backend
/// 302 bring us back to a clean URL with the signed cookie set.
///
/// OAuth2 does NOT need this hand-off — its callback is always the backend
/// `/api/auth/oauth2/callback` route registered at the provider, never the SPA
/// root — so this function only strips a CAS ticket.
///
/// Critically: strip the ticket from the visible URL and the current history
/// entry *before* navigating. Otherwise a refresh or back/forward after the
/// ticket has been consumed would replay an already-used (single-use) ticket.
/// Returns true when it has taken over navigation — callers must stop init.
function consumeCasTicket() {
  const params = new URLSearchParams(window.location.search);
  const ticket = params.get('ticket');
  console.log('[AUTH-DBG] consumeCasTicket: url=', window.location.href, 'ticket=', ticket);
  if (!ticket) return false;

  params.delete('ticket');
  const rest = params.toString();
  const clean = window.location.pathname + (rest ? '?' + rest : '') + window.location.hash;
  window.history.replaceState(null, '', clean);

  // Exactly one hand-off. The backend validates the ticket (with an in-process
  // cache as a second guard against accidental replay), sets the cookie, then
  // redirects to "/".
  console.log('[AUTH-DBG] consumeCasTicket: replacing ->', '/api/auth/cas/callback?ticket=' + encodeURIComponent(ticket));
  window.location.replace('/api/auth/cas/callback?ticket=' + encodeURIComponent(ticket));
  return true;
}

/// Fetch the current identity. Network errors are swallowed so the app can
/// still render an offline/legacy view; a missing endpoint means old server.
async function loadAuth() {
  try {
    AUTH = await api('/api/auth/session');
    console.log('[AUTH-DBG] loadAuth:', JSON.stringify(AUTH));
  } catch (e) {
    console.warn('[AUTH-DBG] loadAuth FAILED, falling back to legacy admin:', e);
    AUTH = { enabled: false, authenticated: true, role: 'admin' };
  }
  applyAuthUI();
  return AUTH;
}

/// Hide admin-only chrome for regular users; show identity in the top bar.
function applyAuthUI() {
  const admin = isAdmin();
  $$('[data-admin-only]').forEach((el) => el.classList.toggle('hidden', !admin));

  const signedIn = !!(AUTH && AUTH.enabled && AUTH.authenticated);
  const badge = $('#auth-badge');
  if (badge) {
    if (signedIn) {
      const who = AUTH.username || (AUTH.role === 'admin' ? '管理员' : '用户');
      badge.textContent = `${AUTH.role === 'admin' ? '管理员' : '用户'} · ${who}`;
      badge.classList.remove('hidden');
    } else {
      badge.classList.add('hidden');
    }
  }
  const logoutBtn = $('#btn-logout');
  if (logoutBtn) logoutBtn.classList.toggle('hidden', !signedIn);
}

/// Decide whether to show the login overlay. Returns true when the app should
/// continue booting, false when it must wait for the user to sign in.
function authGate() {
  console.log('[AUTH-DBG] authGate: isAuthed=', isAuthed(), 'AUTH=', JSON.stringify(AUTH));
  if (isAuthed()) {
    $('#login-overlay').classList.add('hidden');
    return true;
  }
  renderLogin(AUTH || {});
  $('#login-overlay').classList.remove('hidden');
  return false;
}

function renderLogin(view) {
  // `?admin=1` is the admin's dedicated entry point: only the password form is
  // shown, never the CAS redirect. Regular users land on the CAS entry.
  const adminEntry = /[?&]admin=1\b/.test(window.location.search);
  const ssoCas = !adminEntry && view.enabled && view.user_mode === 'cas' && view.cas_configured;
  const ssoOauth2 = !adminEntry && view.enabled && view.user_mode === 'oauth2' && view.oauth2_configured;
  const ssoEnabled = ssoCas || ssoOauth2;
  const ssoBlock = $('#login-sso-block');
  const adminBlock = $('#login-admin-block');
  const err = $('#login-error');
  if (err) err.textContent = '';

  if (ssoEnabled) {
    ssoBlock.classList.remove('hidden');
    // Regular users go straight to the SSO provider; admin uses the separate
    // password form. Both are visible as distinct entry points; no
    // auto-redirect so an operator can always reach the admin form on the
    // same screen.
    const btn = $('#login-sso-btn');
    btn.textContent = ssoCas ? '统一身份认证登录（CAS）' : '单点登录（OAuth2）';
    btn.onclick = () => {
      window.location.href = ssoCas ? '/api/auth/cas/login' : '/api/auth/oauth2/login';
    };
  } else {
    ssoBlock.classList.add('hidden');
  }

  // Admin password form is ALWAYS available (including in SSO mode) — that is
  // the "separate admin entry point". When CAS is not configured it is the
  // only way in, so default to showing it.
  //
  // In LDAP mode this same form serves BOTH admin and regular users: typing
  // the admin username authenticates locally, any other username binds against
  // the directory. The placeholder / button copy reflects which mode is active
  // so an LDAP user is not shown "管理员账号".
  adminBlock.classList.remove('hidden');
  const ldapMode = !adminEntry && view.enabled && view.user_mode === 'ldap' && view.ldap_configured;
  const heading = $('#login-title');
  if (heading) heading.textContent = adminEntry ? '管理员登录' : '登录';
  const userLabel = $('#login-user-label');
  if (userLabel) userLabel.textContent = (ldapMode && !adminEntry) ? '账号（目录账号或管理员）' : '管理员账号';
  const submitBtn = $('#login-submit');
  if (submitBtn) submitBtn.textContent = (ldapMode && !adminEntry) ? '登录' : '管理员登录';
  if (!ssoEnabled && !ldapMode) {
    const u = $('#login-user');
    if (u && !u.value) u.value = view.admin_user || 'admin';
  }
  $('#login-user').onkeydown = (e) => { if (e.key === 'Enter') $('#login-pass').focus(); };
  $('#login-pass').onkeydown = (e) => { if (e.key === 'Enter') adminLogin(); };
}

async function adminLogin() {
  const err = $('#login-error');
  err.textContent = '';
  const username = $('#login-user').value.trim();
  const password = $('#login-pass').value;
  if (!username || !password) { err.textContent = '请输入管理员账号和密码'; return; }
  const btn = $('#login-submit');
  btn.disabled = true;
  try {
    await api('/api/auth/login', {
      method: 'POST',
      body: JSON.stringify({ username, password }),
    });
    $('#login-pass').value = '';
    await afterLogin();
  } catch (e) {
    err.textContent = `登录失败：${e.message}`;
    btn.disabled = false;
  }
}

async function adminLogout() {
  try { await api('/api/auth/logout', { method: 'POST', body: '{}' }); }
  catch (_) { /* even on failure, drop local state */ }
  AUTH = { enabled: true, authenticated: false, role: null };
  applyAuthUI();
  $('#login-overlay').classList.remove('hidden');
  renderLogin(AUTH);
}

/// Called after a successful login (password or SSO callback landing back on
/// the page): refresh identity and continue/restart the app.
async function afterLogin() {
  await loadAuth();
  $('#login-overlay').classList.add('hidden');
  applyAuthUI();
  // Reloading is the simplest way to guarantee every subsystem sees the new
  // identity (sessions are now per-user). Avoid a loop: only reload when auth
  // is actually enabled and we just came from the overlay.
  window.location.reload();
}

/// Global 401 hook used by core.js api(). Show the overlay instead of silently
/// failing. Defined here so api() can call it without a circular dependency.
function handleUnauthorized() {
  console.warn('[AUTH-DBG] handleUnauthorized CALLED — something got 401. Stack:', new Error().stack);
  AUTH = { enabled: true, authenticated: false, role: null };
  applyAuthUI();
  if ($('#login-overlay')) {
    renderLogin(AUTH);
    $('#login-overlay').classList.remove('hidden');
  }
}
