const MILLENNIUM_IS_CLIENT_MODULE=!0,pluginName="daisy";(window.PLUGIN_LIST||={})[pluginName]||={},window.MILLENNIUM_SIDEBAR_NAVIGATION_PANELS||={};let PluginEntryPointMain=function(){var e=(function(exports,API,React){"use strict";
// Daisy — Ubisoft games as native Steam library entries.
//
// This file is the body of the plugin's frontend module. build.mjs wraps it in Millennium's loader format
// (.millennium/Dist/index.js), which calls it with:
//   exports  — the module's exports object (`exports.default` is the plugin entry point)
//   API      — window.MILLENNIUM_API (@steambrew/client: findModuleExport, showModal, ConfirmModal, Navigation, …)
//   React    — window.SP_REACT (Steam's own React)
//
// How it works (all verified against the running Steam client, see README.md):
//   * Library rows: Steam's library is MobX-derived from `appStore.m_mapApps` (appid → CAppOverview). We insert real
//     CAppOverview instances (Steam's own class, taken from an existing entry) under synthetic app ids
//     0x7A000000 + <Ubisoft product id>, so All Games / Installed / search / sorting / collections pick them up.
//   * Details page: `SteamClient.Apps.RegisterForAppDetails(appid, cb)` is answered from here for synthetic ids, so
//     /library/app/<id> renders Steam's native page (hero, logo, PLAY / INSTALL button, play time, last played).
//   * Actions: Steam's own buttons call SteamClient.Apps.RunGame / TerminateApp and SteamClient.Installs.
//     OpenInstallWizard / OpenUninstallWizard. Every SteamClient call whose first argument is a synthetic id is
//     routed here and never reaches the native client (which would otherwise start "removing" the unknown app).
//   * Artwork: the URL builder every library image goes through (B7.BuildLibraryAssetURL) maps synthetic ids to
//     catalog art (or to a Steam app's art via `steam_app_id`); icons come from the community icon hash.
//   * Library: the backend's GetLibrary is `daisy-daemon library --json`: the games the Ubisoft accounts own plus the
//     installed ones. A game whose `steam_app_id` Steam already has as owned (Siege, a Steam-bought Watch_Dogs 2) is
//     not added, so it isn't listed twice.
//   * Steam counterpart: with a `steam_app_id`, the page's links (B7.BuildStoreAppURL / BuildSteamURL /
//     ResolveURL / ExecuteSteamURL) and its public data (activity/news, partner events, associations, descriptions)
//     use the real Steam id; ownership, launch, details and stats stay on the synthetic id. Without one, links fall
//     back to Ubisoft pages.

const PLUGIN = 'daisy';
const TAG = '[daisy]';
const ID_BASE = 0x7a000000; // 2046820352: far above real app ids, below the 2^31 shortcut range
const ID_SPAN = 0x01000000;
const DS = { Launching: 1, Running: 4, ReadyToInstall: 9, ReadyToLaunch: 11 }; // EDisplayStatus
const APP_TYPE_GAME = 1;
// SteamClient namespaces whose calls take an app/game id first; synthetic ids must never reach them natively.
const NAMESPACES = ['Apps', 'Installs', 'Screenshots', 'Downloads', 'Stats', 'GameRecording', 'Cloud'];
const POLL_MS = 3000;
const ICON_CACHE_KEY = 'daisy.iconUrls.v1';

// Every key of Steam's app details object (as of Steam's Nov 2026 client), empty. The details page reads these
// unconditionally (e.g. iterates vecChildConfigApps), so a missing key crashes the page.
const DETAIL_DEFAULTS = () => ({
  unAppID: 0, strDisplayName: '', eDisplayStatus: 0, rtLastTimePlayed: 0, strFlatpakAppID: '', libraryAssets: {},
  strStoreHeaderImage: '', eCloudSync: 0, strLaunchOptions: '', strResolutionOverride: 'Default',
  bOverrideInternalResolution: false, bForceIdentAsSteamDeck: false, vecLanguages: [],
  selectedLanguage: { strShortName: 'english' }, eAutoUpdateValue: 0, eBackgroundDownloads: 0,
  bCloudEnabledForAccount: false, bCloudAvailable: false, strCloudBytesUsed: '', strCloudBytesAvailable: '',
  bCloudEnabledForApp: false, bCloudSyncOnSuspendAvailable: false, bCloudSyncOnSuspendEnabled: false,
  eCloudStatus: 0, nCloudProgressPercent: 0, unEntitledContentApp: 0, lDiskUsageBytes: 0, lDlcUsageBytes: 0,
  nBuildID: 0, rtLastUpdated: 0, iInstallFolder: 0, strInstallFolder: '', rtPurchased: 0,
  bIsThirdPartyUpdater: false, bHasAnyLocalContent: false, bIsSubscribedTo: false, bFreeRemovableLicense: false,
  // SteamIDs are parsed as 64-bit Longs ("" throws); 76561197960265728 is the empty individual SteamID.
  eAppOwnershipFlags: 0, eAppUpdateError: 0, bIsExcludedFromSharing: false, strOwnerSteamID: '76561197960265728',
  bIsFreeApp: false, bDisableUserMediaUpload: false, strLockedBySteamID: '76561197960265728', unMembersPlaying: 0,
  unMemberCopies: 0,
  bHasDifferentCopies: false, unTimedTrialSecondsAllowed: 0, unTimedTrialSecondsPlayed: 0, bOverlayEnabled: false,
  bWorkshopVisible: false, bWorkshopLocked: false, bCommunityMarketPresence: false, strHomepageURL: '',
  strDeveloperName: '', strManualURL: '', strSteamDeckBlogURL: '', strExternalSubscriptionURL: '',
  bCanMoveInstallFolder: false, bRequiresLegacyCDKey: false, bHasAllLegacyCDKeys: false, bShowCDKeyInMenus: false,
  bSupportsCDKeyCopyToClipboard: false, vecLegacyCDKeys: [], vecChildConfigApps: [], vecBetas: [],
  bHasLockedPrivateBetas: false, strSelectedBeta: '',
  achievements: { nAchieved: 0, nTotal: 0, vecAchievedHidden: [], vecHighlight: [], vecUnachieved: [] },
  bAvailableContentOnStore: false, vecDLC: [], vecMusicAlbums: [], nPlaytimeForever: 0, vecScreenShots: [],
  nScreenshots: 0, eEnableThirdPartyControllerConfiguration: 0, bEnableAllowDesktopConfiguration: false,
  eControllerRumblePreference: 0, eControllerRumbleIntensity: 0, eSteamInputControllerMask: 0,
  bSteamInputVRControllerPreferGamepad: false, bShowControllerConfig: false, vecPlatforms: [], strCompatToolName: '',
  strCompatToolDisplayName: '', nCompatToolPriority: 0, vecDeckCompatTestResults: [],
  deckDerivedProperties: {
    requires_manual_keyboard_invoke: false,
    requires_non_controller_launcher_nav: false,
    primary_player_is_controller_slot_0: false,
    non_deck_display_glyphs: false,
  },
  vecSteamOSCompatTestResults: [], vecSteamMachineCompatTestResults: [], vecSteamFrameCompatTestResults: [],
  bHasAIGeneratedContent: false, bStorePagePublished: false, bGamepadRequired: false,
  bControllerSurveyFilledOut: false, bRemotePlayTogether: false, bRPOEnable: false, bFDMEnable: false, eTSOEnable: 0,
});

const appIdFor = (productId) => ID_BASE + Number(productId);
const productIdFor = (appid) => Number(appid) - ID_BASE;

function toId(v) {
  if (typeof v === 'number') return v;
  if (typeof v === 'string' && /^\d{1,12}$/.test(v)) return Number(v);
  return NaN;
}
const isDaisyId = (v) => {
  const n = toId(v);
  return n >= ID_BASE && n < ID_BASE + ID_SPAN;
};
/** The synthetic app id in a SteamClient call's first argument (an id, a gameid string or an array of ids). */
function daisyIdIn(arg) {
  if (Array.isArray(arg)) {
    const hit = arg.find(isDaisyId);
    return hit === undefined ? null : toId(hit);
  }
  return isDaisyId(arg) ? toId(arg) : null;
}
const asList = (v) => (Array.isArray(v) ? v : v && typeof v === 'object' ? Object.values(v) : []);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const nowSec = () => Math.floor(Date.now() / 1000);
const currentSteamId = () => {
  try {
    return window.App?.m_CurrentUser?.strSteamID || null;
  } catch {
    return null;
  }
};

async function waitFor(test, timeoutMs, label) {
  const t0 = Date.now();
  for (;;) {
    try {
      const v = test();
      if (v) return v;
    } catch {}
    if (Date.now() - t0 > timeoutMs) throw new Error(`${TAG} timed out waiting for ${label}`);
    await sleep(200);
  }
}

/** Call the Lua backend; its functions return JSON strings. `window.__DAISY_BACKEND_OVERRIDE` lets a dev harness
 * stand in for the backend when the bundle is injected over CDP without Millennium loading the plugin. */
async function backend(method, args = {}) {
  const override = window.__DAISY_BACKEND_OVERRIDE;
  let v = override ? await override(method, args) : await Millennium.callServerMethod(PLUGIN, method, args);
  if (v && typeof v === 'object' && 'returnValue' in v) v = v.returnValue;
  if (typeof v === 'string') {
    try {
      v = JSON.parse(v);
    } catch {}
  }
  return v && typeof v === 'object' ? v : {};
}

function log(...a) {
  console.log(`%c${TAG}`, 'color:#0af', ...a);
}

function createDaisy() {
  const games = new Map(); // synthetic appid → game record (from the backend, plus UI state)
  const ours = new WeakSet(); // overviews we created
  const detailsById = new Map(); // appid → app details object
  const detailListeners = new Map(); // appid → Set of RegisterForAppDetails callbacks
  const undo = [];
  const unknownCalls = new Set();
  let allowDelete = false;
  let pollTimer = null;
  let lastLibrary = []; // GetLibrary's games, re-applied when Steam's own library may have changed
  let recheckTimer = null;
  const deduped = []; // "<name> (<product id> → Steam <app id>)" for games Steam already has
  let icons = {};
  try {
    icons = JSON.parse(localStorage.getItem(ICON_CACHE_KEY) || '{}') || {};
  } catch {}

  /** Replace obj[key] with make(original); undone by dispose(). Instance-level for prototype methods. */
  function patch(obj, key, make) {
    const own = Object.prototype.hasOwnProperty.call(obj, key);
    const orig = obj[key];
    const next = make(orig);
    try {
      obj[key] = next;
    } catch (e) {
      console.warn(TAG, `cannot patch ${key}`, e);
      return false;
    }
    if (obj[key] !== next) return false;
    undo.push(() => {
      if (obj[key] !== next) return;
      if (own) obj[key] = orig;
      else delete obj[key];
    });
  }

  // ── Steam objects ─────────────────────────────────────────────────────────────────────────────────────────────

  function overviewClass() {
    let any = null;
    for (const o of appStore.m_mapApps.values()) {
      if (!o || typeof o.InitFromProto !== 'function' || ours.has(o)) continue;
      if (typeof o.BHasObservables === 'function' && !o.BHasObservables()) return o.constructor;
      any = any || o.constructor;
    }
    return any;
  }

  function statusOf(g) {
    if (g.running) return DS.Running;
    if (g.launching) return DS.Launching;
    return g.installed ? DS.ReadyToLaunch : DS.ReadyToInstall;
  }

  function makeOverview(g) {
    const Overview = overviewClass();
    const ov = new Overview();
    const appid = appIdFor(g.product_id);
    const played = g.last_played || 0;
    Object.assign(ov, {
      appid,
      display_name: g.name,
      display_name_elanguage: -1,
      sort_as: g.name.toLowerCase(),
      app_type: APP_TYPE_GAME,
      canonicalAppType: APP_TYPE_GAME,
      rt_recent_activity_time: played,
      minutes_playtime_forever: g.playtime_minutes || 0,
      minutes_playtime_last_two_weeks: 0,
      rt_last_time_played: played,
      rt_last_time_played_or_installed: played,
      rt_last_time_locally_played: played,
      rt_purchased_time: 0,
      visible_in_game_list: true,
      subscribed_to: true,
      m_setStoreTags: new Set(),
      m_setStoreCategories: new Set(),
      m_setContentDescriptors: new Set(),
      rt_original_release_date: 0,
      rt_steam_release_date: 0,
      xbox_controller_support: -1,
      size_on_disk: '0',
      library_capsule_filename: 'library_600x900.jpg',
      per_client_data: [
        {
          clientid: '0',
          client_name: 'This machine',
          display_status: statusOf(g),
          status_percentage: 0,
          installed: !!g.installed,
          is_available_on_current_platform: true,
        },
      ],
      most_available_clientid: '0',
      selected_clientid: '0',
      remote_per_client_data: [],
      rt_store_asset_mtime: 0,
      local_cache_version: 0,
      number_of_copies: 1,
      m_gameid: String(appid),
    });
    ours.add(ov);
    return ov;
  }

  /** A value of the same shape with nothing in it (so keys of the details object we don't set still exist). */
  function neutral(v) {
    if (Array.isArray(v)) return [];
    switch (typeof v) {
      case 'string':
        return '';
      case 'number':
        return 0;
      case 'boolean':
        return false;
      case 'object': {
        if (!v) return v;
        const o = {};
        for (const [k, x] of Object.entries(v)) o[k] = neutral(x);
        return o;
      }
      default:
        return undefined;
    }
  }

  function makeDetails(g) {
    const appid = appIdFor(g.product_id);
    // Keys a newer Steam added that DETAIL_DEFAULTS doesn't know yet, emptied, from any real app's details.
    const extra = {};
    for (const d of appDetailsStore.m_mapAppData.values()) {
      if (d && d.details && !isDaisyId(d.details.unAppID)) {
        for (const [k, v] of Object.entries(d.details)) extra[k] = neutral(v);
        break;
      }
    }
    return Object.assign(extra, DETAIL_DEFAULTS(), {
      unAppID: appid,
      strDisplayName: g.name,
      eDisplayStatus: statusOf(g),
      rtLastTimePlayed: g.last_played || 0,
      libraryAssets: {
        strCapsuleImage: 'library_600x900.jpg',
        strHeroImage: 'library_hero.jpg',
        strLogoImage: 'logo.png',
        strHeaderImage: 'header.jpg',
        logoPosition: { pinnedPosition: 'BottomLeft', nWidthPct: 40, nHeightPct: 40 },
      },
      strDeveloperName: g.developer || 'Ubisoft',
      strInstallFolder: g.install_dir || '',
      bHasAnyLocalContent: !!g.installed,
      bIsSubscribedTo: true,
      strOwnerSteamID: currentSteamId() || '76561197960265728',
      unMemberCopies: 1,
      nPlaytimeForever: g.playtime_minutes || 0,
      strResolutionOverride: 'Default',
      selectedLanguage: { strShortName: 'english' },
      vecPlatforms: ['windows'],
      achievements: { nAchieved: 0, nTotal: 0, vecAchievedHidden: [], vecHighlight: [], vecUnachieved: [] },
      bCloudAvailable: false,
      bCloudEnabledForApp: false,
      bCloudEnabledForAccount: false,
      bWorkshopVisible: false,
      bCommunityMarketPresence: false,
      bAvailableContentOnStore: false,
      bStorePagePublished: false,
      bOverlayEnabled: false,
      bCanMoveInstallFolder: false,
      bShowControllerConfig: false,
    });
  }

  function pushDetails(appid) {
    const g = games.get(appid);
    if (!g) return;
    const d = makeDetails(g);
    detailsById.set(appid, d);
    for (const cb of detailListeners.get(appid) || []) {
      try {
        cb(d);
      } catch (e) {
        console.error(TAG, 'details listener', e);
      }
    }
  }

  /** (Re)publish a game: a fresh overview object, so Steam's observers re-render (overviews aren't observable). */
  function upsert(g) {
    const appid = appIdFor(g.product_id);
    games.set(appid, g);
    const ov = makeOverview(g);
    appStore.m_mapApps.set(appid, ov);
    try {
      collectionStore.OnAppOverviewChange([ov], []);
    } catch (e) {
      console.warn(TAG, 'OnAppOverviewChange', e);
    }
    pushDetails(appid);
  }

  function removeApp(appid) {
    games.delete(appid);
    detailsById.delete(appid);
    allowDelete = true;
    try {
      appStore.m_mapApps.delete(appid);
    } finally {
      allowDelete = false;
    }
    try {
      collectionStore.OnAppOverviewChange([], [appid]);
    } catch {}
  }

  function update(appid, changes) {
    const g = games.get(appid);
    if (!g) return;
    Object.assign(g, changes);
    upsert(g);
  }

  // ── Artwork ───────────────────────────────────────────────────────────────────────────────────────────────────

  const ART_KEYS = { 'library_600x900.jpg': 'capsule', 'library_hero.jpg': 'hero', 'logo.png': 'logo', 'header.jpg': 'header' };

  function iconUrl(g) {
    return (g.art && g.art.icon) || (g.steam_app_id && icons[g.steam_app_id]) || null;
  }

  async function fetchIcons() {
    const need = [...new Set([...games.values()].map((g) => g.steam_app_id).filter((id) => id && !icons[id]))];
    if (!need.length) return;
    const q = need.map((id, i) => `appids%5B${i}%5D=${id}`).join('&');
    try {
      const r = await fetch(`https://api.steampowered.com/ICommunityService/GetApps/v1/?${q}`);
      const apps = (await r.json())?.response?.apps || [];
      const B7 = urlBuilder();
      const base = B7?.GetCommunityImageURL?.() || 'https://cdn.fastly.steamstatic.com/steamcommunity/public/';
      for (const a of apps) if (a.icon) icons[a.appid] = `${base}images/apps/${a.appid}/${a.icon}.jpg`;
      try {
        localStorage.setItem(ICON_CACHE_KEY, JSON.stringify(icons));
      } catch {}
      for (const g of games.values()) upsert(g);
    } catch (e) {
      console.warn(TAG, 'icon lookup failed', e);
    }
  }

  let b7 = null;
  function urlBuilder() {
    if (!b7) b7 = API.findModuleExport((e) => e && typeof e.BuildLibraryAssetURL === 'function' && typeof e.BuildStoreAppURL === 'function');
    return b7;
  }

  // ── Actions ───────────────────────────────────────────────────────────────────────────────────────────────────

  function mainWindow() {
    try {
      for (const p of g_PopupManager.GetPopups()) if (p.m_strName && p.m_strName.startsWith('SP Desktop')) return p.m_popup;
    } catch {}
    return window;
  }

  /** Steam's own alert dialog (desktop mode pops it out as a small window, like Steam's dialogs). */
  function notice(title, text) {
    try {
      API.showModal(
        React.createElement(API.ConfirmModal, { strTitle: title, strDescription: text, bAlertDialog: true, strOKButtonText: 'OK' }),
        mainWindow(),
        { strTitle: title, bHideMainWindowForPopouts: false },
      );
    } catch (e) {
      console.warn(TAG, title, text, e);
    }
  }

  async function launch(appid) {
    const g = games.get(appid);
    if (!g) return;
    if (!g.installed) return install(appid);
    if (g.running || g.launching) return;
    log('launch', g.product_id, g.name);
    update(appid, { launching: true });
    let r;
    try {
      r = await backend('Launch', { product_id: g.product_id });
    } catch (e) {
      r = { ok: false, error: String(e) };
    }
    if (!r.ok) {
      update(appid, { launching: false });
      notice(`Couldn't start ${g.name}`, r.error || 'daisy-daemon did not start.');
      return;
    }
    update(appid, { launching: false, running: true, last_played: r.last_played || nowSec() });
    startPolling();
  }

  async function stop(appid) {
    const g = games.get(appid);
    if (!g) return;
    log('stop', g.product_id);
    await backend('Stop', { product_id: g.product_id });
    await poll();
  }

  async function install(appid) {
    const g = games.get(appid);
    if (!g) return;
    const r = await backend('Install', { product_id: g.product_id });
    if (!r.ok) notice(`Install ${g.name}`, r.error || 'Installing is not available yet.');
  }

  async function uninstall(appid) {
    const g = games.get(appid);
    if (!g) return;
    const r = await backend('Uninstall', { product_id: g.product_id });
    if (!r.ok) notice(`Uninstall ${g.name}`, r.error || 'Uninstalling is not available yet.');
  }

  async function poll() {
    let st;
    try {
      st = await backend('GetStatus');
    } catch {
      return;
    }
    let anyRunning = false;
    for (const p of asList(st.products)) {
      const appid = appIdFor(p.product_id);
      const g = games.get(appid);
      if (!g) continue;
      anyRunning = anyRunning || !!p.running;
      if (g.running !== !!p.running || g.playtime_minutes !== p.playtime_minutes || g.last_played !== p.last_played) {
        update(appid, { running: !!p.running, launching: false, playtime_minutes: p.playtime_minutes, last_played: p.last_played });
      }
    }
    if (!anyRunning) stopPolling();
  }

  function startPolling() {
    if (!pollTimer) pollTimer = setInterval(poll, POLL_MS);
  }
  function stopPolling() {
    if (pollTimer) clearInterval(pollTimer);
    pollTimer = null;
  }

  // ── Interception ──────────────────────────────────────────────────────────────────────────────────────────────

  function handleNative(ns, key, args) {
    const appid = daisyIdIn(args[0]);
    switch (`${ns}.${key}`) {
      case 'Apps.RegisterForAppDetails': {
        const cb = args[1];
        if (typeof cb !== 'function') return { unregister() {} };
        if (!detailListeners.has(appid)) detailListeners.set(appid, new Set());
        detailListeners.get(appid).add(cb);
        const d = detailsById.get(appid);
        if (d) setTimeout(() => cb(d), 0);
        return { unregister: () => detailListeners.get(appid)?.delete(cb) };
      }
      case 'Apps.RunGame':
        launch(appid);
        return undefined;
      case 'Apps.TerminateApp':
      case 'Apps.CancelLaunch':
        stop(appid);
        return undefined;
      case 'Apps.GetLaunchOptionsForApp':
        return Promise.resolve([]);
      case 'Installs.OpenInstallWizard':
        install(appid);
        return undefined;
      case 'Installs.OpenUninstallWizard':
        uninstall(appid);
        return undefined;
    }
    if (!unknownCalls.has(`${ns}.${key}`)) {
      unknownCalls.add(`${ns}.${key}`);
      log(`kept SteamClient.${ns}.${key} away from the native client for`, appid);
    }
    if (key.startsWith('RegisterFor')) return { unregister() {} };
    return Promise.resolve(undefined);
  }

  function installPatches() {
    // SteamClient: synthetic ids never reach the native client.
    for (const ns of NAMESPACES) {
      const obj = SteamClient[ns];
      if (!obj) continue;
      for (const key of Object.keys(obj)) {
        if (typeof obj[key] !== 'function') continue;
        patch(obj, key, (orig) =>
          function (...args) {
            if (args.length && daisyIdIn(args[0]) !== null) return handleNative(ns, key, args);
            return orig.apply(this, args);
          },
        );
      }
    }

    // appStore: Steam sends "removed" for app ids it doesn't know; keep ours unless we remove them.
    const map = appStore.m_mapApps;
    patch(map, 'delete', (orig) =>
      function (k) {
        if (!allowDelete && games.has(k)) return false;
        return orig.call(this, k);
      },
    );
    patch(map, 'set', (orig) =>
      function (k, v) {
        if (games.has(k) && !ours.has(v)) return this; // a native overview for a synthetic id: ignore
        return orig.call(this, k, v);
      },
    );

    // Icons in the game list and elsewhere.
    patch(appStore, 'GetIconURLForApp', (orig) =>
      function (ov) {
        const g = ov && games.get(ov.appid);
        return g ? iconUrl(g) : orig.apply(this, arguments);
      },
    );
    patch(appStore, 'GetCachedIconURLsForApp', (orig) =>
      function (ov) {
        const g = ov && games.get(ov.appid);
        if (!g) return orig.apply(this, arguments);
        const u = iconUrl(g);
        return u ? [u] : [];
      },
    );

    // Library art (capsule, hero, logo, header) and every link on the details page.
    const B7 = urlBuilder();
    if (B7) {
      patch(B7, 'BuildLibraryAssetURL', (orig) =>
        function (appid, file, t) {
          const g = games.get(toId(appid));
          if (!g) return orig.apply(this, arguments);
          const explicit = g.art && g.art[ART_KEYS[file]];
          if (explicit) return explicit;
          if (g.steam_app_id) return orig.call(this, g.steam_app_id, file, t);
          return orig.apply(this, arguments);
        },
      );
      // Store Page / DLC / Points Shop are built as finished URLs from the app id.
      for (const key of ['BuildStoreAppURL', 'BuildStoreAppDlcURL', 'BuildAppPointsShopURL']) {
        patch(B7, key, (orig) =>
          function (appid, ...rest) {
            const g = games.get(toId(appid));
            if (!g) return orig.apply(this, arguments);
            if (g.steam_app_id) return orig.call(this, g.steam_app_id, ...rest);
            return fallbackUrl(g, key);
          },
        );
      }
      // Community Hub / Discussions / Guides / Workshop / Market / Support: `steam://url/<Name>/<appid>`, which the
      // client resolves (BuildSteamURL); ResolveURL is the same table resolved in JS.
      for (const key of ['BuildSteamURL', 'ResolveURL']) {
        patch(B7, key, (orig) =>
          function (name, ...args) {
            const hit = args.map(toId).find((a) => games.has(a));
            if (hit === undefined) return orig.apply(this, arguments);
            const g = games.get(hit);
            if (!g.steam_app_id) return fallbackUrl(g, name);
            return orig.call(this, name, ...args.map(realId));
          },
        );
      }
    } else {
      console.warn(TAG, 'library asset URL builder not found; artwork will be missing');
    }

    // Safety net for steam:// URLs built elsewhere with the synthetic id (string concatenation we can't patch).
    if (SteamClient.URL && typeof SteamClient.URL.ExecuteSteamURL === 'function') {
      patch(SteamClient.URL, 'ExecuteSteamURL', (orig) =>
        function (url, ...rest) {
          return orig.call(this, typeof url === 'string' ? rewriteIdsInUrl(url) : url, ...rest);
        },
      );
    }

    // Page data that is per-app public Steam content, not ownership: read it for the real Steam app instead.
    //   appActivityStore  → the Activity feed (news / patch notes / friends' posts about the game)
    //   appDetailsStore   → Info panel (developer / publisher / franchise, description) and the spotlight
    //   partner events    → "Featured" news block and event details
    // Launch, install state, play time and the details object itself stay on the synthetic id.
    aliasAppIdArgs(window.appActivityStore, [
      'GetAppActivity',
      'FetchLatestActivity',
      'FetchLatestActivityFromServer',
      'RequestRestoreActivity',
      'FetchActivityHistory',
    ]);
    aliasAppIdArgs(appDetailsStore, [
      'GetAssociations',
      'RequestAssociationData',
      'GetDescriptions',
      'RequestDescriptionsData',
      'GetAppDetailsSpotlight',
      'RequestAppDetailsSpotlight',
      'GetAjaxLibraryAppDetails',
    ]);
    const events = API.findModuleExport((e) => e && typeof e.InternalLoadAdjacentPartnerEvents === 'function');
    if (events) aliasAppIdArgs(events, ['InternalLoadAdjacentPartnerEvents'], 3);
  }

  /** The real Steam app id for a synthetic one that has a Steam counterpart (same type: number or string). */
  function realId(v) {
    if (!isDaisyId(v)) return v;
    const g = games.get(toId(v));
    if (!g || !g.steam_app_id) return v;
    return typeof v === 'string' ? String(g.steam_app_id) : Number(g.steam_app_id);
  }

  /** Make `obj[method](…)` see the real Steam app id at `argIndex` instead of a synthetic one. */
  function aliasAppIdArgs(obj, methods, argIndex = 0) {
    if (!obj) return;
    for (const m of methods) {
      if (typeof obj[m] !== 'function') continue;
      patch(obj, m, (orig) =>
        function (...args) {
          if (args.length > argIndex) args[argIndex] = realId(args[argIndex]);
          return orig.apply(this, args);
        },
      );
    }
  }

  /** Replace synthetic ids that are whole path/query tokens of a URL with their Steam app ids. */
  function rewriteIdsInUrl(url) {
    return url.replace(/(^|[\/=])(\d{10})(?=$|[\/?&#])/g, (m, pre, id) => (isDaisyId(id) ? pre + realId(id) : m));
  }

  /** Where a link goes for a game with no Steam counterpart: Ubisoft's own pages. */
  function fallbackUrl(g, linkName) {
    const q = encodeURIComponent(g.name);
    if (/^Help|Support/i.test(linkName)) return 'https://www.ubisoft.com/help';
    if (/Store|Dlc|PointsShop/i.test(linkName)) return `https://store.ubisoft.com/search?q=${q}`;
    return `https://www.ubisoft.com/search?gss-q=${q}`; // Community hub, discussions, guides, news, workshop, market
  }

  // ── Lifecycle ─────────────────────────────────────────────────────────────────────────────────────────────────

  async function refresh() {
    let lib = {};
    for (let attempt = 0; attempt < 10; attempt++) {
      try {
        lib = await backend('GetLibrary');
        if (lib.ok) break;
      } catch (e) {
        lib = { ok: false, error: String(e) };
      }
      await sleep(1000);
    }
    if (!lib.ok) {
      console.warn(TAG, 'GetLibrary failed', lib.error);
      return;
    }
    log('daisy-daemon:', lib.daemon || '(not found)', '| accounts:', asList(lib.accounts).length, '| source:', lib.source || '?');
    for (const e of asList(lib.errors)) console.warn(TAG, 'account skipped:', e.display_name, e.error);
    lastLibrary = asList(lib.games);
    applyLibrary(lastLibrary);
    // Steam may still be filling its library when we start: check the duplicates again once it has settled.
    clearTimeout(recheckTimer);
    recheckTimer = setTimeout(() => applyLibrary(lastLibrary), 20000);
  }

  /** Whether Steam's own library has `steamAppId` as a game the user has (owned, or shared with them). */
  function ownedInSteam(steamAppId) {
    const o = window.appStore?.m_mapApps?.get(Number(steamAppId));
    if (!o) return false;
    try {
      return !!((typeof o.BIsOwned === 'function' && o.BIsOwned()) || (typeof o.BIsOwnedByAnotherUser === 'function' && o.BIsOwnedByAnotherUser()));
    } catch (e) {
      return false;
    }
  }

  /**
   * Show `list` (GetLibrary's games) in Steam's library, minus the games Steam already has: a Ubisoft game whose
   * `steam_app_id` the user owns in Steam (Siege, a Steam-bought Watch_Dogs 2) would otherwise appear twice.
   */
  function applyLibrary(list) {
    const seen = new Set();
    const skipped = [];
    for (const raw of list) {
      const id = Number(raw.product_id);
      if (!(id > 0) || id >= ID_SPAN) continue;
      if (raw.steam_app_id && ownedInSteam(raw.steam_app_id)) {
        skipped.push(`${raw.name} (${id} → Steam ${raw.steam_app_id})`);
        continue;
      }
      const appid = appIdFor(id);
      seen.add(appid);
      const prev = games.get(appid) || {};
      upsert({ ...prev, ...raw, product_id: id, name: String(raw.name || `Ubisoft ${id}`), running: !!(prev.running || raw.running), launching: false });
    }
    for (const appid of [...games.keys()]) if (!seen.has(appid)) removeApp(appid);
    deduped.splice(0, deduped.length, ...skipped);
    if ([...games.values()].some((g) => g.running)) startPolling();
    log('library:', [...games.values()].map((g) => `${g.name} (${g.product_id}${g.installed ? '' : ', not installed'})`).join(', ') || '(empty)');
    if (skipped.length) log('already in Steam, not added:', skipped.join(', '));
  }

  async function start() {
    await waitFor(
      () => window.appStore?.m_mapApps?.size > 0 && window.appDetailsStore?.m_mapAppData && window.collectionStore && window.SteamClient?.Apps && overviewClass(),
      180000,
      'Steam library stores',
    );
    installPatches();
    await refresh();
    fetchIcons();
  }

  function dispose() {
    clearTimeout(recheckTimer);
    stopPolling();
    for (const appid of [...games.keys()]) removeApp(appid);
    while (undo.length) undo.pop()();
  }

  // `keptAway`: SteamClient calls for synthetic ids that were answered here instead of by the native client.
  // `deduped`: library games left out because Steam already has them (see applyLibrary).
  return { start, dispose, refresh, games, appIdFor, productIdFor, poll, keptAway: unknownCalls, deduped, ownedInSteam };
}

exports.default = async function () {
  // A re-injected bundle (Millennium reload, dev harness) replaces the previous instance cleanly.
  try {
    window.__DAISY?.dispose?.();
  } catch (e) {
    console.warn(TAG, 'previous instance dispose failed', e);
  }
  const daisy = createDaisy();
  window.__DAISY = daisy;
  // Don't hold up Millennium's plugin loader: the library may take a while to load.
  daisy.start().catch((e) => console.error(TAG, 'start failed', e));
};

Object.defineProperty(exports,"__esModule",{value:!0});return exports})({},window.MILLENNIUM_API,window.SP_REACT);return e};(async()=>{const e=PluginEntryPointMain();Object.assign(window.PLUGIN_LIST[pluginName],{...e,__millennium_internal_plugin_name_do_not_use_or_change__:pluginName});const t=await e.default();t&&void 0!==t.content&&void 0!==t.icon&&(window.MILLENNIUM_SIDEBAR_NAVIGATION_PANELS[pluginName]=t),MILLENNIUM_BACKEND_IPC.postMessage(1,{pluginName})})();
