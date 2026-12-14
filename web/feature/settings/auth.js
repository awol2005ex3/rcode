'use strict';

/* settings/auth.js — 登录 tab: admin password / CAS / LDAP / OAuth2 config
   (mutually exclusive sections) plus the site icon picker. Secrets are never
   returned by the server: a blank input means "keep", "-" clears. */

/// Load the auth view into the 登录 tab (admin only). Fields are masked by the
/// server: password is never returned, so the input stays blank = "keep".
async function loadAuthSettings() {
  if (!isAdmin()) return;
  try {
    const a = await api('/api/auth/settings');
    $('#auth-enabled').checked = !!a.enabled;
    $('#auth-admin-user').value = a.admin_user || 'admin';
    $('#auth-admin-pass').value = '';
    $('#auth-user-mode').value = a.user_mode || 'cas';
    $('#auth-ttl').value = a.session_ttl_secs || 43200;
    $('#cas-server-url').value = a.cas.server_url || '';
    $('#cas-login-path').value = a.cas.login_path || '/login';
    $('#cas-validate-path').value = a.cas.validate_path || '/validate';
    $('#cas-logout-path').value = a.cas.logout_path || '/logout';
    $('#cas-service-path').value = a.cas.service_path || '/api/auth/cas/callback';
    $('#cas-srcsys').value = a.cas.srcsys || '';
    $('#cas-tls-reject').checked = a.cas.tls_reject !== false;
    $('#ldap-server-url').value = (a.ldap && a.ldap.server_url) || '';
    $('#ldap-bind-dn').value = (a.ldap && a.ldap.bind_dn_template) || '{}@corp.com';
    $('#ldap-use-starttls').checked = !!(a.ldap && a.ldap.use_starttls);
    $('#ldap-tls-reject').checked = !a.ldap || a.ldap.tls_reject !== false;
    $('#ldap-timeout').value = (a.ldap && a.ldap.timeout_secs) || 5;
    $('#oauth2-client-id').value = (a.oauth2 && a.oauth2.client_id) || '';
    // Client secret is never returned by the server: the field stays blank =
    // "keep existing". "-" clears.
    $('#oauth2-client-secret').value = '';
    $('#oauth2-authorize-url').value = (a.oauth2 && a.oauth2.authorize_url) || '';
    $('#oauth2-token-url').value = (a.oauth2 && a.oauth2.token_url) || '';
    $('#oauth2-userinfo-url').value = (a.oauth2 && a.oauth2.userinfo_url) || '';
    $('#oauth2-username-field').value = (a.oauth2 && a.oauth2.userinfo_username_field) || 'preferred_username';
    $('#oauth2-scope').value = (a.oauth2 && a.oauth2.scope) || '';
    $('#oauth2-tls-reject').checked = !a.oauth2 || a.oauth2.tls_reject !== false;
    $('#oauth2-timeout').value = (a.oauth2 && a.oauth2.timeout_secs) || 10;
    // Reflect which of the three (mutually exclusive) SSO sections is active.
    syncAuthSections();
  } catch (err) {
    appendNote(`读取登录配置失败：${err.message}`, 'error');
  }
}

/// Build the auth patch from the form and PUT it to the dedicated endpoint.
async function saveAuthSettings() {
  if (!isAdmin()) return;
  const patch = {
    enabled: $('#auth-enabled').checked,
    admin_user: $('#auth-admin-user').value.trim(),
    admin_password: $('#auth-admin-pass').value,
    user_mode: $('#auth-user-mode').value,
    session_ttl_secs: Number($('#auth-ttl').value) || 43200,
    cas_server_url: $('#cas-server-url').value.trim(),
    cas_login_path: $('#cas-login-path').value.trim(),
    cas_validate_path: $('#cas-validate-path').value.trim(),
    cas_logout_path: $('#cas-logout-path').value.trim(),
    cas_service_path: $('#cas-service-path').value.trim(),
    cas_srcsys: $('#cas-srcsys').value.trim(),
    cas_tls_reject: $('#cas-tls-reject').checked,
    ldap_server_url: $('#ldap-server-url').value.trim(),
    ldap_bind_dn_template: $('#ldap-bind-dn').value.trim(),
    ldap_use_starttls: $('#ldap-use-starttls').checked,
    ldap_tls_reject: $('#ldap-tls-reject').checked,
    ldap_timeout_secs: Number($('#ldap-timeout').value) || 5,
    oauth2_client_id: $('#oauth2-client-id').value.trim(),
    oauth2_client_secret: $('#oauth2-client-secret').value,
    oauth2_authorize_url: $('#oauth2-authorize-url').value.trim(),
    oauth2_token_url: $('#oauth2-token-url').value.trim(),
    oauth2_userinfo_url: $('#oauth2-userinfo-url').value.trim(),
    oauth2_userinfo_username_field: $('#oauth2-username-field').value.trim(),
    oauth2_scope: $('#oauth2-scope').value.trim(),
    oauth2_tls_reject: $('#oauth2-tls-reject').checked,
    oauth2_timeout_secs: Number($('#oauth2-timeout').value) || 10,
  };
  await api('/api/auth/settings', { method: 'PUT', body: JSON.stringify(patch) });
  $('#auth-admin-pass').value = '';
  $('#oauth2-client-secret').value = '';
  await loadAuth();
}

/// Only the section matching the selected 普通用户登录模式 is relevant: CAS /
/// LDAP / OAuth2 are mutually exclusive, so hide the other two to make the
/// active configuration obvious. All three stay reachable by switching the
/// dropdown, so nothing is lost.
function syncAuthSections() {
  const mode = $('#auth-user-mode').value;
  const show = (id, on) => {
    const el = document.getElementById(id);
    if (el) el.classList.toggle('hidden', !on);
  };
  show('oauth2-section', mode === 'oauth2');
  // CAS settings live in a section without a dedicated id (they are the first
  // .settings-section in the 登录 pane); tag it dynamically so we can hide it.
  const panes = document.querySelectorAll('.settings-pane[data-pane="login"] .settings-section');
  panes.forEach((sec) => {
    if (sec.id === 'oauth2-section') return;
    const head = sec.querySelector('.settings-head strong');
    const title = head ? head.textContent : '';
    if (title === '普通用户默认配置') return; // applies to every mode
    if (title === 'CAS 服务器') { sec.classList.toggle('hidden', mode !== 'cas'); return; }
    if (title === 'LDAP 登录') { sec.classList.toggle('hidden', mode !== 'ldap'); }
  });
}

document.addEventListener('change', (e) => {
  if (e.target && e.target.id === 'auth-user-mode') syncAuthSections();
});

/// Show the uploaded icon preview; hide the element when only a glyph is set.
function renderIconPreview(value) {
  const img = $('#cfg-icon-preview');
  if (!img) return;
  if (value && value.startsWith('data:')) {
    img.src = value;
    img.style.display = 'inline-block';
  } else {
    img.removeAttribute('src');
    img.style.display = 'none';
  }
}

/// Wire the icon upload / clear buttons. The picked file is read as a data
/// URL and written straight into S.settings.site_icon (survives re-render and
/// is submitted on 保存配置).
function bindIconUpload() {
  const btn = $('#btn-upload-icon');
  const file = $('#cfg-site-icon-file');
  const clear = $('#btn-clear-icon');
  if (btn && file && !file.dataset.bound) {
    file.dataset.bound = '1';
    btn.onclick = () => file.click();
    file.onchange = () => {
      const f = file.files && file.files[0];
      if (!f) return;
      const reader = new FileReader();
      reader.onload = () => {
        S.settings.site_icon = reader.result; // data URL
        renderIconPreview(S.settings.site_icon);
      };
      reader.readAsDataURL(f);
      file.value = '';
    };
  }
  if (clear) {
    clear.onclick = () => {
      S.settings.site_icon = $('#cfg-site-icon').value.trim() || 'r';
      renderIconPreview(S.settings.site_icon);
    };
  }
  const glyph = $('#cfg-site-icon');
  if (glyph && !glyph.dataset.bound) {
    glyph.dataset.bound = '1';
    // Typing in the glyph field replaces any uploaded image (the two are
    // mutually exclusive: an image wins over a glyph until cleared).
    glyph.oninput = () => {
      S.settings.site_icon = glyph.value.trim() || 'r';
      renderIconPreview(S.settings.site_icon);
    };
  }
}
