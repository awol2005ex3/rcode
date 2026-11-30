'use strict';

/* plugins — frontend-only plugin runtime.
 *
 * The server discovers `plugin.yaml` bundles and exposes them via `/api/plugins`.
 * This file fetches that manifest, injects each plugin's CSS/JS, and offers a
 * small registration API. No plugin code runs in the server process: a plugin
 * is just JS/CSS that decorates the UI.
 *
 * Register a tool-call renderer from a plugin script:
 *
 *   RcodePlugins.registerToolRender({
 *     name: 'plugin-test1',
 *     render(ctx) {                 // ctx = { name, args, result, text,
 *                                   //         state, duration, isError }
 *       return '<div>…</div>';      // HTML string, or null to decline
 *     },
 *     mount(el, ctx) { // optional: bind listeners after innerHTML is set
 *     },
 *   });
 *
 * Which tool a plugin renders is declared in plugin.yaml (`tools:` list); an
 * empty list / `["*"]` means every tool. The manifest is authoritative — a
 * plugin cannot widen its reach from JS. `render` may additionally narrow it
 * via an optional `tools` field on the registration object.
 */

const RcodePlugins = {
  loaded: false,
  manifest: { plugins: [], roots: [], errors: [] },
  // plugin name -> tools array from plugin.yaml
  manifestTools: Object.create(null),
  // registered tool-call renderers
  renders: [],
  // set during script injection so a plugin need not repeat its own name
  current: null,
};

/**
 * Fetch the manifest and inject every plugin's assets. CSS is injected first,
 * then JS one file at a time (awaiting onload) so `RcodePlugins.current` points
 * at the right plugin while its script executes. Failures are isolated: one
 * broken plugin never blocks the rest or the app.
 */
async function loadPlugins() {
  try {
    RcodePlugins.manifest = await api('/api/plugins');
  } catch (err) {
    console.warn('[plugins] 清单加载失败：', err);
    return;
  }
  const plugins = RcodePlugins.manifest.plugins || [];

  // Inject stylesheets first so plugin JS sees its own CSS rules.
  for (const plugin of plugins) {
    for (const asset of plugin.assets || []) {
      if (asset.kind !== 'css') continue;
      const link = document.createElement('link');
      link.rel = 'stylesheet';
      link.href = asset.url;
      link.dataset.plugin = plugin.name;
      document.head.appendChild(link);
    }
  }

  // Then scripts, serialized per plugin so registration is deterministic.
  for (const plugin of plugins) {
    RcodePlugins.manifestTools[plugin.name] = plugin.tools || [];
    for (const asset of plugin.assets || []) {
      if (asset.kind !== 'js') continue;
      try {
        RcodePlugins.current = plugin.name;
        await injectPluginScript(asset.url, plugin.name);
      } catch (err) {
        console.warn(`[plugins] ${plugin.name} 脚本加载失败：`, err);
      } finally {
        RcodePlugins.current = null;
      }
    }
  }

  RcodePlugins.loaded = true;
  if (plugins.length) {
    console.log(`[plugins] 已加载 ${plugins.length} 个前端插件`);
  }
  // Tool cards may have been replayed before plugins finished loading —
  // re-render them now so plugin output appears on historical events too.
  for (const item of S.tools) {
    if (item.el && item.el.isConnected) updateToolCard(item);
  }
}

function injectPluginScript(url, pluginName) {
  return new Promise((resolve, reject) => {
    const script = document.createElement('script');
    script.src = url;
    script.dataset.plugin = pluginName;
    script.onload = () => resolve();
    script.onerror = () => reject(new Error(`加载脚本失败 ${url}`));
    document.head.appendChild(script);
  });
}

/** Plugin-side API: register a tool-call renderer. */
RcodePlugins.registerToolRender = function registerToolRender(spec) {
  if (!spec || typeof spec.render !== 'function') {
    console.warn('[plugins] registerToolRender 需要一个 render 函数');
    return;
  }
  RcodePlugins.renders.push({
    name: spec.name || RcodePlugins.current || `anonymous-${RcodePlugins.renders.length + 1}`,
    tools: Array.isArray(spec.tools) ? spec.tools : [],
    render: spec.render,
    mount: typeof spec.mount === 'function' ? spec.mount : null,
  });
};

// Friendly alias used by some plugins.
RcodePlugins.register = RcodePlugins.registerToolRender;

/** Expose the global for plugin scripts (they run in page scope). */
window.RcodePlugins = RcodePlugins;

function pluginAllowsTool(pluginName, tools, toolName) {
  const manifestTools = RcodePlugins.manifestTools[pluginName];
  const check = (list) => !list || list.length === 0 ||
    list.some((t) => t === '*' || t.toLowerCase() === String(toolName).toLowerCase());
  return check(manifestTools) && check(tools);
}

/**
 * Produce plugin-rendered HTML for a tool call, or null if no plugin claims it.
 * Kept null-safe: a throwing plugin degrades to the default `<pre>` output.
 */
function renderToolOutput(item) {
  if (!RcodePlugins.loaded || !RcodePlugins.renders.length) return null;
  const ctx = {
    name: item.name,
    args: item.args,
    result: item.result,
    text: item.text,
    state: item.state,
    duration: item.duration,
    isError: item.state === 'err',
  };
  for (const entry of RcodePlugins.renders) {
    if (!pluginAllowsTool(entry.name, entry.tools, item.name)) continue;
    try {
      const html = entry.render(ctx);
      if (typeof html === 'string') {
        item._pluginEntry = entry;
        return html;
      }
    } catch (err) {
      console.warn(`[plugins] ${entry.name} 渲染出错：`, err);
    }
  }
  return null;
}

/** Call the winning plugin's optional mount hook after innerHTML is written. */
function mountToolOutput(item) {
  const entry = item._pluginEntry;
  if (!entry || !entry.mount) return;
  const ctx = {
    name: item.name,
    args: item.args,
    result: item.result,
    text: item.text,
    state: item.state,
    duration: item.duration,
    isError: item.state === 'err',
  };
  try {
    entry.mount(item.el, ctx);
  } catch (err) {
    console.warn(`[plugins] ${entry.name} mount 出错：`, err);
  }
}
