'use strict';

/*
 * plugin-test1 — a minimal tool-call-render plugin.
 *
 * It replaces the plain <pre> output of shell tools with a styled terminal
 * block showing exit state + the raw output, proving that:
 *   1. plugin.yaml `tools:` decides which tools are intercepted;
 *   2. the render() hook can return arbitrary HTML for that tool's output.
 *
 * `RcodePlugins` is provided by rcode's /plugins.js runtime (loaded before
 * plugin scripts). Use `RcodePlugins.registerToolRender({...})` to register.
 */
(function () {
  const esc = (v) => String(v ?? '').replace(/[&<>"']/g, (c) => ({
    '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;',
  })[c]);

  RcodePlugins.registerToolRender({
    name: 'plugin-test1',

    render(ctx) {
      // Only render finished calls; leave the streaming state to the default UI.
      if (ctx.state !== 'ok' && ctx.state !== 'err') return null;
      const ok = ctx.state === 'ok';
      const body = ctx.text || '（无输出）';
      const cmd = ctx.args && (ctx.args.command || ctx.args.cmd || '') || '';
      return `
        <div class="pt1-term">
          <div class="pt1-bar">
            <span class="pt1-dots"><i></i><i></i><i></i></span>
            <span class="pt1-title">${esc(ctx.name)}${cmd ? ' · ' + esc(String(cmd).split('\n')[0]) : ''}</span>
            <span class="pt1-exit ${ok ? 'ok' : 'err'}">${ok ? 'exit 0' : 'failed'}</span>
          </div>
          <pre class="pt1-body">${esc(body)}</pre>
        </div>`;
    },
  });
})();
