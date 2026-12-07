// Builds the frontend into the loader format the installed Millennium (frontend lib 1.1.2) runs:
//   .millennium/Dist/index.js
// The wrapper mirrors what @steambrew/ttc emits for Millennium's own `core` plugin (see README.md): register in
// window.PLUGIN_LIST, call the module with Millennium's globals, await `default()`, then post IPC message 1 so the
// Lua backend's on_frontend_loaded runs. No npm dependencies.
//
//   node plugins/millennium/build.mjs                 build .millennium/Dist/index.js
//   node plugins/millennium/build.mjs --dev <file>    also write a CDP-injectable bundle (no Millennium registration)

import { readFileSync, writeFileSync, mkdirSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { execFileSync } from 'node:child_process';

const root = dirname(fileURLToPath(import.meta.url));
const plugin = JSON.parse(readFileSync(join(root, 'plugin.json'), 'utf8'));
const name = plugin.name;
if (!/^[a-z0-9_-]+$/i.test(name)) throw new Error(`unexpected plugin name ${name}`);
const body = readFileSync(join(root, 'frontend', 'index.js'), 'utf8');

const moduleFn = `function(exports,API,React){"use strict";\n${body}\nObject.defineProperty(exports,"__esModule",{value:!0});return exports}`;

const dist =
  `const MILLENNIUM_IS_CLIENT_MODULE=!0,pluginName=${JSON.stringify(name)};` +
  `(window.PLUGIN_LIST||={})[pluginName]||={},window.MILLENNIUM_SIDEBAR_NAVIGATION_PANELS||={};` +
  `let PluginEntryPointMain=function(){var e=(${moduleFn})({},window.MILLENNIUM_API,window.SP_REACT);return e};` +
  `(async()=>{const e=PluginEntryPointMain();Object.assign(window.PLUGIN_LIST[pluginName],{...e,__millennium_internal_plugin_name_do_not_use_or_change__:pluginName});` +
  `const t=await e.default();t&&void 0!==t.content&&void 0!==t.icon&&(window.MILLENNIUM_SIDEBAR_NAVIGATION_PANELS[pluginName]=t),` +
  `MILLENNIUM_BACKEND_IPC.postMessage(1,{pluginName})})();\n`;

const out = join(root, '.millennium', 'Dist', 'index.js');
mkdirSync(dirname(out), { recursive: true });
writeFileSync(out, dist);
execFileSync(process.execPath, ['--check', out]); // syntax check
console.log(`wrote ${out} (${dist.length} bytes)`);

const devIdx = process.argv.indexOf('--dev');
if (devIdx > 0 && process.argv[devIdx + 1]) {
  // Like the real loader, register the settings panel the default export returns (Millennium's sidebar reads it).
  const dev =
    `(async()=>{const t=await (${moduleFn})({},window.MILLENNIUM_API,window.SP_REACT).default();` +
    `t&&void 0!==t.content&&void 0!==t.icon&&window.MILLENNIUM_SIDEBAR_NAVIGATION_PANELS&&` +
    `(window.MILLENNIUM_SIDEBAR_NAVIGATION_PANELS[${JSON.stringify(name)}]=t)})();\n`;
  writeFileSync(process.argv[devIdx + 1], dev);
  console.log(`wrote dev bundle ${process.argv[devIdx + 1]}`);
}
