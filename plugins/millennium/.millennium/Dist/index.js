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
//   * Install / uninstall: INSTALL opens Steam's confirm dialog with an install-folder field; the backend runs
//     `daisy-daemon install|uninstall --json` in the background and GetJobStatus is polled every second. While it
//     runs, the game shows Steam's own DOWNLOADING (7) / INSTALLING (3) / UNINSTALLING (2) state with
//     `status_percentage` ("<name> - 42%" in the list), and the details page's status block (its class patched for
//     Daisy apps only) shows Steam's own "42% Complete" with Steam's progress bar. Its PAUSE button
//     (Downloads.EnableAllDownloads(false)) offers to stop the Daisy download instead of pausing Steam's.
//   * Updates: an installed game whose build isn't the latest (`update_available` from `library --json`) shows Steam's
//     UPDATE REQUIRED (20) with the blue UPDATE button, which calls Downloads.ResumeAppUpdate: that runs
//     `daisy-daemon update` as a job, shown as UPDATING (6) with the same progress, then back to PLAY.
//   * Ubisoft accounts: managed in Daisy's panel in Millennium's settings sidebar (stored accounts with ★ default,
//     Set Default, Remove, Add Ubisoft account → daisy-daemon's sign-in window). On a game's page, only when 2+
//     stored accounts own it, an "<account> ▾" button beside the gear picks which one plays it (saved per game by
//     the backend, passed as `--account` to run / install / update); with one owner the page is untouched.
//     Steam's bottom Downloads bar and Downloads page are left alone: they show the native client's download queue.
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
// EDisplayStatus values as Steam's library renders them (checked one by one against the client: 2 "UNINSTALLING",
// 3 "INSTALLING", 7 "DOWNLOADING" with the PAUSE button and "<name> - NN%" in the game list).
const DS = {
  Launching: 1, Uninstalling: 2, Installing: 3, Running: 4, Updating: 6, Downloading: 7, ReadyToInstall: 9, ReadyToLaunch: 11,
  UpdateRequired: 20,
};
const JOB_POLL_MS = 1000;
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

/** Steam's own string for `token` (in the client's language), `%1$s`… filled with `args`; `fallback` is its English. */
function steamString(token, fallback, ...args) {
  let s;
  try {
    s = window.LocalizationManager?.LocalizeString(token);
  } catch {}
  if (typeof s !== 'string' || !s) s = fallback;
  return args.reduce((acc, a, i) => acc.split(`%${i + 1}$s`).join(String(a)), s);
}

/** `s` as a sentence: capitalised, ending in a full stop. */
function sentence(s) {
  s = String(s || '').trim();
  if (!s) return s;
  s = s[0].toUpperCase() + s.slice(1);
  return /[.!?]$/.test(s) ? s : `${s}.`;
}

/** A running install/uninstall job (GetJobStatus) of game record `g`, or null. */
const activeJob = (g) => (g && g.job && g.job.state === 'running' ? g.job : null);

/**
 * The line under the status on the details page, in Steam's own words, the way its GetDetailsText words a native
 * download: `#Downloads_State_PercentComplete` ("42% Complete") while downloading, `#Downloads_State_<update state>`
 * ("Starting Download", "Validating", "Finalizing", "Installing") around it, and nothing for UNINSTALLING (Steam shows
 * no detail line there).
 */
function jobDetailsText(j) {
  if (j.kind === 'uninstall') return '';
  switch (j.phase) {
    case 'downloading':
      return steamString('#Downloads_State_PercentComplete', '%1$s% Complete', Math.trunc(Number(j.percent) || 0));
    case 'planning':
      return steamString('#Downloads_State_Validating', 'Validating');
    case 'finalizing':
      return steamString('#Downloads_State_Finalizing', 'Finalizing');
    case 'post_install':
      return steamString('#Downloads_State_Installing', 'Installing');
    default: // ownership, manifest, or no event yet
      return steamString('#Downloads_State_Starting', 'Starting Download');
  }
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
  let jobTimer = null;
  const handledJobs = new Set(); // "<product id>:<started>" of finished jobs already acted on
  let lastLibrary = []; // GetLibrary's games, re-applied when Steam's own library may have changed
  let recheckTimer = null;
  // Set by dispose(): nothing may add games, patches, timers or page elements afterwards, even from a call that was
  // already waiting on the backend, or from a settings panel that is still on screen.
  let disposed = false;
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
    const j = activeJob(g);
    if (j) {
      if (j.kind === 'uninstall') return DS.Uninstalling;
      if (j.kind === 'update') return DS.Updating;
      return j.phase === 'finalizing' || j.phase === 'post_install' ? DS.Installing : DS.Downloading;
    }
    if (g.running) return DS.Running;
    if (g.launching) return DS.Launching;
    if (g.installed && g.update_available === true) return DS.UpdateRequired;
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
          status_percentage: activeJob(g) ? Math.floor(activeJob(g).percent || 0) : 0,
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
    if (disposed) return;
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
        { strTitle: title, bHideMainWindowForPopouts: false, popupWidth: 560, popupHeight: 260 },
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

  /** Steam's confirm dialog with our own body (`description`: text or React nodes). */
  function confirmDialog({ title, description, okText, cancelText, destructive, onOK, onCancel, width, height }) {
    try {
      API.showModal(
        React.createElement(API.ConfirmModal, {
          strTitle: title,
          strDescription: description,
          strOKButtonText: okText,
          strCancelButtonText: cancelText || 'Cancel',
          bDestructiveWarning: !!destructive,
          onOK,
          onCancel,
        }),
        mainWindow(),
        { strTitle: title, bHideMainWindowForPopouts: false, ...(width ? { popupWidth: width, popupHeight: height } : {}) },
      );
    } catch (e) {
      console.warn(TAG, title, e);
    }
  }

  /** The install dialog: the game, an editable install folder (remembered by the backend), Install / Cancel. */
  function InstallBody({ g, initial, resumable, error, onDir }) {
    const [dir, setDir] = React.useState(initial);
    const change = (e) => {
      setDir(e.target.value);
      onDir(e.target.value);
    };
    const note = resumable
      ? 'An unfinished download is in this folder: Daisy picks up where it stopped.'
      : "Daisy downloads the game from Ubisoft's servers. If you stop the download, INSTALL resumes it from this folder.";
    return React.createElement(
      'div',
      { className: 'daisy-install-dialog' },
      React.createElement('div', { style: { marginBottom: 14 } }, `Install ${g.name} with Daisy.`),
      React.createElement(API.TextField, { label: 'Install folder', value: dir, onChange: change, focusOnMount: true }),
      error && React.createElement('div', { style: { color: '#e5534b', marginTop: 8 } }, error),
      React.createElement('div', { style: { marginTop: 10, fontSize: 12, color: '#8b929a' } }, note),
    );
  }

  async function install(appid, again = {}) {
    const g = games.get(appid);
    if (!g || g.installed || activeJob(g)) return;
    let d = {};
    try {
      d = await backend('GetInstallDefaults', { product_id: g.product_id, name: g.name });
    } catch {}
    let dir = again.dir || d.dir || '';
    confirmDialog({
      title: `Install ${g.name}`,
      description: React.createElement(InstallBody, { g, initial: dir, resumable: !!d.resumable && !again.dir, error: again.error, onDir: (v) => (dir = v) }),
      okText: 'Install',
      width: 640,
      height: again.error ? 380 : 350,
      onOK: () => startInstall(appid, dir),
    });
  }

  async function startInstall(appid, dir) {
    const g = games.get(appid);
    if (!g) return;
    let r;
    try {
      // The executable comes from the backend's own copy of the library, not from here.
      r = await backend('StartInstall', { product_id: g.product_id, install_dir: dir });
    } catch (e) {
      r = { ok: false, error: String(e) };
    }
    if (!r.ok) {
      install(appid, { dir, error: r.error || 'daisy-daemon did not start.' }); // the dialog again, with the reason
      return;
    }
    log('install', g.product_id, 'into', r.install_dir || dir, 'pid', r.pid);
    update(appid, { job: { kind: 'install', state: 'running', started: r.started, phase: 'ownership', percent: 0, install_dir: r.install_dir || dir } });
    startJobPolling();
  }

  function uninstall(appid) {
    const g = games.get(appid);
    if (!g || activeJob(g)) return;
    const where = g.install_dir || 'its install folder';
    confirmDialog({
      title: `Uninstall ${g.name}`,
      description: `Uninstall ${g.name}? This will remove the game files from ${where}. Your saves will be kept.`,
      okText: 'Uninstall',
      destructive: true,
      width: 600,
      height: 260,
      onOK: async () => {
        let r;
        try {
          r = await backend('StartUninstall', { product_id: g.product_id });
        } catch (e) {
          r = { ok: false, error: String(e) };
        }
        if (!r.ok) {
          notice(`Couldn't uninstall ${g.name}`, r.error || 'daisy-daemon did not start.');
          return;
        }
        log('uninstall', g.product_id, 'pid', r.pid);
        update(appid, { job: { kind: 'uninstall', state: 'running', started: r.started, phase: 'uninstalling', percent: 0 } });
        startJobPolling();
      },
    });
  }

  /** UPDATE (Steam's Downloads.ResumeAppUpdate) on an installed Daisy game: `daisy-daemon update` in the background. */
  async function startUpdate(appid) {
    const g = games.get(appid);
    if (!g || !g.installed || activeJob(g)) return;
    let r;
    try {
      r = await backend('StartUpdate', { product_id: g.product_id });
    } catch (e) {
      r = { ok: false, error: String(e) };
    }
    if (!r.ok) {
      notice(`Couldn't update ${g.name}`, sentence(r.error || 'daisy-daemon did not start.'));
      return;
    }
    log('update', g.product_id, 'pid', r.pid);
    update(appid, { job: { kind: 'update', state: 'running', started: r.started, phase: 'ownership', percent: 0, install_dir: r.install_dir || g.install_dir } });
    startJobPolling();
  }

  /** Steam's PAUSE on a Daisy download: offer to stop it (the downloaded data stays; INSTALL/UPDATE resumes). */
  function cancelDownload(appid) {
    const g = games.get(appid);
    const j = activeJob(g);
    if (!j || (j.kind !== 'install' && j.kind !== 'update')) return;
    const updating = j.kind === 'update';
    confirmDialog({
      title: updating ? `Stop updating ${g.name}?` : `Stop downloading ${g.name}?`,
      description: `What is already downloaded stays in ${j.install_dir || g.install_dir || 'the install folder'}. Click ${updating ? 'UPDATE' : 'INSTALL'} to resume.`,
      okText: updating ? 'Stop update' : 'Stop download',
      cancelText: 'Keep downloading',
      width: 560,
      height: 250,
      onOK: async () => {
        const r = await backend('CancelJob', { product_id: g.product_id });
        log('cancel', g.product_id, r);
        await pollJobs();
      },
    });
  }

  // ── Ubisoft accounts ──────────────────────────────────────────────────────────────────────────────────────────
  //
  // Managing accounts (★ default, Set Default, Remove, Add Ubisoft account → daisy-daemon's sign-in window, polled
  // until it closes, then the library is reloaded) lives in Daisy's panel in Millennium's settings sidebar
  // (`SettingsPanel`, returned by the plugin's default export). A game page only gets the account picker, and only
  // when 2+ stored accounts own that game.

  const accounts = { list: [], adding: false, message: '', listeners: new Set() };
  let loginTimer = null;

  function setAccounts(changes) {
    Object.assign(accounts, changes);
    for (const f of accounts.listeners) {
      try {
        f();
      } catch {}
    }
  }

  async function loadAccounts() {
    let r;
    try {
      r = await backend('GetAccounts');
    } catch (e) {
      r = { ok: false, error: String(e) };
    }
    if (!r.ok) return setAccounts({ message: sentence(r.error || 'daisy-daemon did not answer.') });
    setAccounts({ list: asList(r.accounts), adding: !!r.adding });
    if (r.adding) watchLogin();
  }

  function watchLogin() {
    if (loginTimer || disposed) return;
    loginTimer = setInterval(async () => {
      let r;
      try {
        r = await backend('GetLoginStatus');
      } catch {
        return;
      }
      if (r.state === 'running' || disposed) return;
      clearInterval(loginTimer);
      loginTimer = null;
      const added = asList(r.added);
      const list = r.accounts ? asList(r.accounts) : accounts.list;
      if (r.state !== 'finished') return setAccounts({ adding: false, list });
      setAccounts({
        adding: false,
        list,
        message: added.length
          ? `Signed in as ${added.map((a) => a.display_name).join(', ')}. Its games are being added to your library.`
          : 'The sign-in window was closed. No account was added.',
      });
      if (added.length) refresh();
    }, 1500);
  }

  async function addAccount() {
    if (disposed) return;
    setAccounts({ message: '' });
    let r;
    try {
      r = await backend('AddAccount');
    } catch (e) {
      r = { ok: false, error: String(e) };
    }
    if (!r.ok) return setAccounts({ message: sentence(r.error || 'daisy-daemon did not start.') });
    setAccounts({ adding: true, message: 'Sign in to Ubisoft in the window that opened.' });
    watchLogin();
  }

  async function accountAction(method, profileId) {
    if (disposed) return;
    let r;
    try {
      r = await backend(method, { profile_id: profileId });
    } catch (e) {
      r = { ok: false, error: String(e) };
    }
    if (!r.ok) return setAccounts({ message: sentence(r.error || 'daisy-daemon did not answer.') });
    setAccounts({ list: asList(r.accounts), message: '' });
    refresh(); // owners, the account each game uses, and (after a removal) which games are listed
  }

  function removeAccount(a) {
    if (disposed) return;
    confirmDialog({
      title: `Remove ${a.display_name}?`,
      description: `Daisy forgets this Ubisoft account and its saved sign-in. Games only this account owns leave your library.`,
      okText: 'Remove',
      destructive: true,
      width: 560,
      height: 250,
      onOK: () => accountAction('RemoveAccount', a.profile_id),
    });
  }

  /** The account game `appid` plays as: the picker's label changes at once, and back if the backend refuses. */
  async function setGameAccount(appid, profileId) {
    const g = games.get(appid);
    if (!g) return;
    const before = g.account;
    g.account = profileId;
    syncAccountPickers();
    let r;
    try {
      r = await backend('SetGameAccount', { product_id: g.product_id, profile_id: profileId });
    } catch (e) {
      r = { ok: false, error: String(e) };
    }
    if (!r.ok) {
      g.account = before;
      syncAccountPickers();
      notice(`Couldn't change the account for ${g.name}`, sentence(r.error || 'daisy-daemon did not answer.'));
      return;
    }
    update(appid, { account: r.account, account_choice: r.account_choice || null });
    syncAccountPickers();
  }

  // Account pictures: GetAvatar keeps them on disk (re-fetched weekly) and they're asked for once per session here,
  // so opening the settings sidebar again costs nothing. null: none (the panel shows the account's initial).
  const avatars = new Map(); // profile id → data: URL | null | 'loading'
  const AVATAR_URL_RE = /^data:image\/(png|jpeg);base64,[A-Za-z0-9+/]+=*$/;

  function avatarFor(profileId) {
    if (disposed) return null;
    const v = avatars.get(profileId);
    if (v !== undefined) return v === 'loading' ? null : v;
    avatars.set(profileId, 'loading');
    backend('GetAvatar', { profile_id: profileId })
      .catch((e) => ({ ok: false, error: String(e) }))
      .then((r) => {
        if (disposed) return;
        const url = r && r.ok && typeof r.url === 'string' && AVATAR_URL_RE.test(r.url) ? r.url : null;
        avatars.set(profileId, url);
        // Offline with nothing saved yet: ask again later (GetAvatar itself waits 10 minutes between tries).
        if (!url && !(r && r.ok && r.missing && !r.offline)) setTimeout(() => avatars.get(profileId) === null && avatars.delete(profileId), 600000);
        if (url) setAccounts({});
      });
    return null;
  }

  /** The stored accounts that own game `g` (in the accounts' order). */
  function ownersOf(g) {
    const owners = new Set(asList(g && g.accounts));
    return accounts.list.filter((a) => owners.has(a.profile_id));
  }

  // What the Millennium settings panel (see `SettingsPanel` below) uses: the shared account state and its actions.
  const accountsUI = {
    state: accounts,
    get disposed() {
      return disposed;
    },
    subscribe(f) {
      accounts.listeners.add(f);
      return () => accounts.listeners.delete(f);
    },
    load: loadAccounts,
    avatar: avatarFor,
    add: addAccount,
    setDefault: (profileId) => accountAction('SetDefaultAccount', profileId),
    remove: removeAccount,
    runtime: null, // set below
  };

  // ── Replace Ubisoft Connect ───────────────────────────────────────────────────────────────────────────────────
  //
  // The settings panel's switch. GetRuntimeStatus says whether it is on (read-only); flipping it asks for
  // administrator approval (SetRuntimeEnabled starts the elevated step without waiting for it) and polls
  // GetRuntimeJobStatus until it is done. The switch only ever shows what the status says afterwards, so a declined
  // UAC prompt or a failed setup leaves it where it was, with a one-line reason under it.

  // unavailable: the status couldn't be read (no daisy-daemon, say), so the switch can't be trusted or used.
  const runtime = { loaded: false, unavailable: false, active: false, problem: '', busy: null, target: null, message: '', error: '' };
  let runtimeTimer = null;

  function setRuntime(changes) {
    Object.assign(runtime, changes);
    setAccounts({}); // the panel listens to the account state's listeners
  }

  function applyRuntimeStatus(st) {
    if (!st || typeof st !== 'object') return;
    setRuntime({ loaded: true, unavailable: false, active: st.active === true, problem: typeof st.problem === 'string' ? st.problem : '' });
  }

  async function loadRuntime() {
    let r;
    try {
      r = await backend('GetRuntimeStatus');
    } catch (e) {
      r = { ok: false, error: String(e) };
    }
    if (disposed) return;
    if (!r.ok) return setRuntime({ loaded: true, unavailable: true, error: sentence(r.error || 'daisy-daemon did not answer.') });
    applyRuntimeStatus(r);
    if (r.job && r.job.state === 'running') {
      setRuntime({ busy: r.job.phase === 'working' ? 'working' : 'approval', target: r.job.action === 'enable' });
      watchRuntimeJob();
    } else if (runtime.error && !runtime.busy) {
      setRuntime({ error: '' });
    }
  }

  function watchRuntimeJob() {
    if (runtimeTimer || disposed) return;
    runtimeTimer = setInterval(async () => {
      let r;
      try {
        r = await backend('GetRuntimeJobStatus');
      } catch {
        return;
      }
      if (disposed) return;
      if (r.state === 'running') return setRuntime({ busy: r.phase === 'working' ? 'working' : 'approval' });
      clearInterval(runtimeTimer);
      runtimeTimer = null;
      if (r.state !== 'finished') {
        // No step on record (Steam restarted meanwhile): whatever the status says now.
        setRuntime({ busy: null, target: null });
        return loadRuntime();
      }
      if (r.status) applyRuntimeStatus(r.status);
      const on = r.action === 'enable';
      let message = '', error = '';
      if (r.cancelled) message = 'Administrator approval was declined. Nothing changed.';
      else if (!r.succeeded) error = sentence(r.error || 'It didn’t work.');
      else message = on ? 'Ubisoft games now start through Daisy.' : 'Ubisoft Connect is back in charge of your Ubisoft games.';
      setRuntime({ busy: null, target: null, message, error });
      if (!r.status) loadRuntime();
    }, 1000);
  }

  async function setRuntimeEnabled(enabled) {
    if (disposed || runtime.busy || !runtime.loaded || runtime.unavailable) return;
    setRuntime({ busy: 'approval', target: enabled, message: '', error: '' });
    let r;
    try {
      r = await backend('SetRuntimeEnabled', { enabled: !!enabled });
    } catch (e) {
      r = { ok: false, error: String(e) };
    }
    if (disposed) return;
    if (!r.ok) return setRuntime({ busy: null, target: null, error: sentence(r.error || 'daisy-daemon did not start.') });
    watchRuntimeJob();
  }

  accountsUI.runtime = {
    state: runtime,
    load: loadRuntime,
    toggle: () => setRuntimeEnabled(!runtime.active),
  };

  // ── The per-game account picker ───────────────────────────────────────────────────────────────────────────────
  //
  // On a Daisy game's page, and only when 2+ stored accounts own the game: a "<account> ▾" button at the start of
  // the gear / info / favourite row (it takes the gear's own classes, so Steam's height, fill and hover apply). It
  // opens a menu drawn like Steam's, listing the owning accounts with a check on the one in use;
  // picking one saves it (SetGameAccount) and relabels the button. With one owner nothing is added to the page.

  const CARET =
    '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" width="10" height="10" fill="currentColor" style="flex:none">' +
    '<path d="M2.3 5.3a1 1 0 0 1 1.4 0L8 9.6l4.3-4.3a1 1 0 1 1 1.4 1.4l-5 5a1 1 0 0 1-1.4 0l-5-5a1 1 0 0 1 0-1.4z"/></svg>';
  let pickerObserver = null;
  let pickerCheck = null;
  let openMenu = null; // { el, appid, close }

  /** The owning accounts of Daisy app `appid` when there's a choice (2+), else null. */
  function pickerOwners(appid) {
    const owners = appid === null ? [] : ownersOf(games.get(appid));
    return owners.length >= 2 ? owners : null;
  }

  function accountName(profileId) {
    const a = accounts.list.find((x) => x.profile_id === profileId);
    return a ? a.display_name : 'Ubisoft account';
  }

  function closeAccountMenu() {
    if (!openMenu) return;
    const m = openMenu;
    openMenu = null;
    m.close();
  }

  function openAccountMenu(btn, appid) {
    if (openMenu && openMenu.appid === appid) return closeAccountMenu();
    closeAccountMenu();
    const doc = btn.ownerDocument;
    const g = games.get(appid);
    const owners = pickerOwners(appid);
    if (!g || !owners) return;
    // Steam's own menu look (its context-menu rules: the gradient, the shadow, #b8bcbf text, a white highlight),
    // inline: Steam's desktop menus are separate popup windows whose classes don't paint inside the page.
    const menu = doc.createElement('div');
    menu.setAttribute('data-daisy-account-menu', '');
    menu.setAttribute('role', 'menu');
    const r = btn.getBoundingClientRect();
    Object.assign(menu.style, {
      position: 'fixed', top: `${Math.round(r.bottom + 4)}px`, left: '0px', minWidth: `${Math.max(220, Math.round(r.width))}px`,
      zIndex: 1600, padding: '4px', boxSizing: 'border-box', userSelect: 'none',
      background: 'radial-gradient(at 50% 0%, rgb(60, 64, 71) 0%, rgb(60, 64, 71) 50%, rgb(51, 54, 61) 100%)',
      boxShadow: 'rgba(0, 0, 0, 0.67) 0px 10px 32px 0px', fontFamily: '"Motiva Sans", Arial, sans-serif',
    });
    const header = doc.createElement('div');
    header.textContent = `Play ${g.name} as`;
    Object.assign(header.style, {
      padding: '6px 12px 4px', fontSize: '11px', letterSpacing: '0.06em', textTransform: 'uppercase', color: 'rgb(139, 146, 154)', whiteSpace: 'nowrap',
    });
    menu.appendChild(header);
    for (const a of owners) {
      const on = g.account === a.profile_id;
      const item = doc.createElement('div');
      item.setAttribute('role', 'menuitemradio');
      item.setAttribute('aria-checked', String(on));
      item.setAttribute('data-profile-id', a.profile_id);
      const idle = { background: 'transparent', color: on ? 'rgb(255, 255, 255)' : 'rgb(184, 188, 191)' };
      Object.assign(item.style, {
        display: 'flex', alignItems: 'center', gap: '8px', padding: '6px 12px', fontSize: '14px', lineHeight: '20px',
        cursor: 'pointer', whiteSpace: 'nowrap', ...idle,
      });
      const check = doc.createElement('span');
      check.textContent = on ? '✓' : '';
      Object.assign(check.style, { width: '14px', flex: 'none', textAlign: 'center', color: on ? 'rgb(26, 159, 255)' : 'inherit' });
      const name = doc.createElement('span');
      name.textContent = a.display_name;
      name.style.flex = '1';
      item.append(check, name);
      if (a.default) {
        const badge = doc.createElement('span');
        badge.textContent = 'Default';
        Object.assign(badge.style, { fontSize: '11px', opacity: '0.6', marginLeft: '16px' });
        item.appendChild(badge);
      }
      item.addEventListener('mouseenter', () => Object.assign(item.style, { background: 'rgb(220, 222, 223)', color: 'rgb(14, 20, 27)' }));
      item.addEventListener('mouseleave', () => Object.assign(item.style, idle));
      item.addEventListener('click', (e) => {
        e.stopPropagation();
        closeAccountMenu();
        if (!on) setGameAccount(appid, a.profile_id);
      });
      menu.appendChild(item);
    }
    doc.body.appendChild(menu);
    // Right-aligned under the button (it sits at the right edge of the page), kept inside the window.
    const vw = doc.documentElement.clientWidth;
    menu.style.left = `${Math.round(Math.max(8, Math.min(r.right - menu.offsetWidth, vw - menu.offsetWidth - 8)))}px`;
    const outside = (e) => {
      if (!menu.contains(e.target) && !btn.contains(e.target)) closeAccountMenu();
    };
    const esc = (e) => {
      if (e.key === 'Escape') closeAccountMenu();
    };
    doc.addEventListener('mousedown', outside, true);
    doc.addEventListener('keydown', esc, true);
    btn.setAttribute('aria-expanded', 'true');
    openMenu = {
      el: menu,
      appid,
      close: () => {
        doc.removeEventListener('mousedown', outside, true);
        doc.removeEventListener('keydown', esc, true);
        btn.setAttribute('aria-expanded', 'false');
        menu.remove();
      },
    };
  }

  function syncAccountPickers() {
    pickerCheck = null;
    if (disposed) return;
    let doc;
    try {
      doc = mainWindow().document;
    } catch {
      return;
    }
    if (!doc) return;
    const appid = shownDaisyApp();
    const owners = pickerOwners(appid);
    if (openMenu && openMenu.appid !== appid) closeAccountMenu();
    for (const row of doc.querySelectorAll('.AppButtonsContainer')) {
      let btn = row.querySelector(':scope > [data-daisy-account-picker]');
      if (!owners) {
        if (btn) btn.remove();
        continue;
      }
      if (!btn) {
        const like = row.querySelector('.MenuButton:not(.FavoriteButton):not([data-daisy-account-picker])'); // the gear
        btn = doc.createElement('div');
        btn.className = like ? like.className : 'MenuButton Focusable';
        btn.setAttribute('data-daisy-account-picker', '');
        btn.setAttribute('role', 'button');
        btn.setAttribute('tabindex', '0');
        btn.setAttribute('aria-haspopup', 'menu');
        btn.setAttribute('aria-expanded', 'false');
        btn.title = 'Ubisoft account for this game';
        Object.assign(btn.style, {
          width: 'auto', minWidth: '0', padding: '0 10px 0 12px', display: 'flex', alignItems: 'center', gap: '8px',
          fontSize: '13px', fontWeight: '500', letterSpacing: '0.02em', whiteSpace: 'nowrap', cursor: 'pointer',
        });
        btn.innerHTML = `<span data-label></span>${CARET}`;
        btn.addEventListener('click', (e) => {
          e.stopPropagation();
          const id = shownDaisyApp();
          if (id !== null) openAccountMenu(btn, id);
        });
        btn.addEventListener('keydown', (e) => {
          if (e.key === 'Enter' || e.key === ' ') {
            e.preventDefault();
            btn.click();
          }
        });
        row.insertBefore(btn, row.firstChild);
      }
      const label = accountName(games.get(appid).account);
      const span = btn.querySelector('[data-label]');
      if (span && span.textContent !== label) span.textContent = label;
    }
  }

  function watchAccountPickers() {
    let doc;
    try {
      doc = mainWindow().document;
    } catch {}
    if (!doc || pickerObserver || disposed) return;
    pickerObserver = new MutationObserver((records) => {
      // Our own button and menu changing don't need another pass.
      if (records.every((r) => r.target.closest?.('[data-daisy-account-picker],[data-daisy-account-menu]'))) return;
      if (!pickerCheck) pickerCheck = setTimeout(syncAccountPickers, 150);
    });
    pickerObserver.observe(doc.body, { childList: true, subtree: true });
    syncAccountPickers();
  }

  function unwatchAccountPickers() {
    closeAccountMenu();
    if (pickerObserver) pickerObserver.disconnect();
    pickerObserver = null;
    clearTimeout(pickerCheck);
    pickerCheck = null;
    try {
      for (const b of mainWindow().document.querySelectorAll('[data-daisy-account-picker],[data-daisy-account-menu]')) b.remove();
    } catch {}
  }

  /** A job update from GetJobStatus: progress while it runs; once it is over, flip the game's state (once). */
  function applyJob(appid, job) {
    const g = games.get(appid);
    if (!g || !job) return;
    const prev = g.job;
    if (job.state === 'running') {
      if (!prev || prev.percent !== job.percent || prev.phase !== job.phase || prev.downloaded !== job.downloaded || prev.state !== 'running') {
        update(appid, { job });
      }
      return;
    }
    const key = `${job.product_id}:${job.started}`;
    if (handledJobs.has(key)) return;
    handledJobs.add(key);
    // Only a job this session saw running is acted on (a restarted Steam gets the outcome from GetLibrary).
    if (!prev || prev.state !== 'running' || (prev.started != null && prev.started !== job.started)) return;
    const err = sentence((job.error && job.error.message) || 'daisy-daemon stopped unexpectedly');
    log(job.kind, g.product_id, job.state, job.error || '');
    if (job.kind === 'install') {
      if (job.state === 'finished') {
        update(appid, { job: null, installed: true, install_dir: job.install_dir || g.install_dir, exe: job.exe || g.exe });
      } else {
        update(appid, { job: null });
        if (job.state === 'failed') notice(`Couldn't install ${g.name}`, `${err} Click INSTALL to try again: the download resumes where it stopped.`);
      }
    } else if (job.kind === 'update') {
      if (job.state === 'finished') {
        // On the latest build: back to PLAY.
        update(appid, { job: null, installed: true, update_available: false, install_dir: job.install_dir || g.install_dir });
      } else {
        update(appid, { job: null });
        if (job.state === 'failed') notice(`Couldn't update ${g.name}`, `${err} Click UPDATE to try again: the download resumes where it stopped.`);
      }
    } else if (job.state === 'finished') {
      update(appid, { job: null, installed: false, install_dir: '', exe: null, running: false });
    } else {
      update(appid, { job: null });
      // daisy-daemon's locked-files error already says what to do; others get the hint.
      const hint = /again/i.test(err) ? '' : ' Close the game and anything using its files, then uninstall again.';
      notice(`Couldn't uninstall ${g.name}`, err + hint);
    }
  }

  async function pollJobs() {
    let r;
    try {
      r = await backend('GetJobStatus');
    } catch {
      return;
    }
    const seen = new Set();
    for (const job of asList(r.jobs)) {
      const appid = appIdFor(job.product_id);
      seen.add(appid);
      applyJob(appid, job);
    }
    // A job the backend no longer reports (state reset, plugin reinstalled): stop showing it.
    for (const [appid, g] of games) if (activeJob(g) && !seen.has(appid)) update(appid, { job: null });
    if (![...games.values()].some(activeJob)) stopJobPolling();
  }

  function startJobPolling() {
    if (!jobTimer && !disposed) jobTimer = setInterval(pollJobs, JOB_POLL_MS);
  }
  function stopJobPolling() {
    if (jobTimer) clearInterval(jobTimer);
    jobTimer = null;
  }

  /** The Daisy app whose page the main window shows (/library/app/<id>), or null. */
  function shownDaisyApp() {
    try {
      for (const w of SteamUIStore.WindowStore.SteamUIWindows) {
        const m = /\/library\/app\/(\d+)/.exec(w.m_history?.location?.pathname || '');
        if (m && games.has(Number(m[1]))) return Number(m[1]);
      }
    } catch {}
    return null;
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
    if (!pollTimer && !disposed) pollTimer = setInterval(poll, POLL_MS);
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
      // UPDATE on an "Update Required" (20) game calls ResumeAppUpdate(appid, clientid) (checked in the client).
      case 'Downloads.ResumeAppUpdate':
      case 'Downloads.QueueAppUpdate':
        startUpdate(appid);
        return Promise.resolve(true);
      case 'Downloads.SuspendAppUpdate':
        cancelDownload(appid);
        return Promise.resolve(true);
    }
    if (!unknownCalls.has(`${ns}.${key}`)) {
      unknownCalls.add(`${ns}.${key}`);
      log(`kept SteamClient.${ns}.${key} away from the native client for`, appid);
    }
    if (key.startsWith('RegisterFor')) return { unregister() {} };
    return Promise.resolve(undefined);
  }

  function installPatches() {
    if (disposed) return;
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

    // PAUSE on a details page calls Downloads.EnableAllDownloads(false, …): that would pause every Steam download,
    // and Daisy's isn't one of them. On the page of a game Daisy is downloading, it offers to stop that download.
    if (SteamClient.Downloads && typeof SteamClient.Downloads.EnableAllDownloads === 'function') {
      patch(SteamClient.Downloads, 'EnableAllDownloads', (orig) =>
        function (enable, ...rest) {
          const appid = enable === false ? shownDaisyApp() : null;
          const kind = appid !== null ? activeJob(games.get(appid))?.kind : null;
          if (kind === 'install' || kind === 'update') {
            cancelDownload(appid);
            return Promise.resolve();
          }
          return orig.call(this, enable, ...rest);
        },
      );
    }

    // The details page's status block (DOWNLOADING + "NN% Complete" + progress bar) reads Steam's own download
    // overview; for a Daisy job it shows the job's progress instead, and doesn't jump to Steam's Downloads page.
    const StatusPanel = API.findModuleExport(
      (e) => typeof e === 'function' && e.prototype && typeof e.prototype.GetProgressBarPct === 'function' && typeof e.prototype.GetDetailsText === 'function',
    );
    if (StatusPanel) {
      const gameOf = (self) => games.get(self?.props?.overview?.appid);
      const jobOf = (self) => activeJob(gameOf(self));
      // UPDATE REQUIRED with no job yet: Steam's panel would read a native download that doesn't exist ("0% Complete"
      // and an empty bar); the title alone says it.
      const awaitingUpdate = (self) => {
        const g = gameOf(self);
        return !!g && !activeJob(g) && statusOf(g) === DS.UpdateRequired;
      };
      const proto = StatusPanel.prototype;
      patch(proto, 'GetDetailsText', (orig) =>
        function () {
          const j = jobOf(this);
          if (j) return jobDetailsText(j);
          return awaitingUpdate(this) ? '' : orig.apply(this, arguments);
        },
      );
      patch(proto, 'GetProgressBarPct', (orig) =>
        function () {
          const j = jobOf(this);
          if (!j) return awaitingUpdate(this) ? -1 : orig.apply(this, arguments);
          return (j.kind === 'install' || j.kind === 'update') && j.phase === 'downloading' ? Number(j.percent) || 0 : -1;
        },
      );
      if (typeof proto.GoToDownloads === 'function') {
        patch(proto, 'GoToDownloads', (orig) =>
          function () {
            if (gameOf(this)) return undefined;
            return orig.apply(this, arguments);
          },
        );
      }
    } else {
      console.warn(TAG, "details status panel not found; the page shows DOWNLOADING without Daisy's progress");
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
    for (let attempt = 0; attempt < 10 && !disposed; attempt++) {
      try {
        lib = await backend('GetLibrary');
        if (lib.ok) break;
      } catch (e) {
        lib = { ok: false, error: String(e) };
      }
      await sleep(1000);
    }
    if (disposed) return;
    if (!lib.ok) {
      console.warn(TAG, 'GetLibrary failed', lib.error);
      return;
    }
    log('daisy-daemon:', lib.daemon || '(not found)', '| accounts:', asList(lib.accounts).length, '| source:', lib.source || '?');
    for (const e of asList(lib.errors)) console.warn(TAG, 'account skipped:', e.display_name, e.error);
    setAccounts({ list: asList(lib.accounts) });
    lastLibrary = asList(lib.games);
    applyLibrary(lastLibrary);
    syncAccountPickers(); // owners or labels may have changed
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
    if (disposed) return;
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
      // A job keeps showing until pollJobs sees how it ended (GetLibrary only reports running jobs).
      const job = raw.job || (activeJob(prev) ? prev.job : null);
      upsert({
        ...prev, ...raw, job, product_id: id, name: String(raw.name || `Ubisoft ${id}`), running: !!(prev.running || raw.running), launching: false,
        update_available: raw.update_available === true, account: raw.account || null, account_choice: raw.account_choice || null,
      });
    }
    for (const appid of [...games.keys()]) if (!seen.has(appid)) removeApp(appid);
    deduped.splice(0, deduped.length, ...skipped);
    if ([...games.values()].some((g) => g.running)) startPolling();
    if ([...games.values()].some(activeJob)) startJobPolling();
    log('library:', [...games.values()].map((g) => `${g.name} (${g.product_id}${g.installed ? '' : ', not installed'})`).join(', ') || '(empty)');
    if (skipped.length) log('already in Steam, not added:', skipped.join(', '));
  }

  // ── Self-update ───────────────────────────────────────────────────────────────────────────────────────────────
  //
  // Once per Steam start: CheckForUpdates (the backend throttles it to every 6 hours and does everything in a
  // detached script), then GetUpdateStatus every few seconds while that runs. When a newer Daisy has been installed,
  // Steam's own dialog offers to restart Steam (once per version: the backend only says `updated` once).

  let updateTimer = null;
  let updatePolls = 0;
  const UPDATE_POLL_MS = 4000;
  const UPDATE_MAX_POLLS = 240; // 16 minutes; the backend stops a stuck updater after 15

  async function checkForUpdates() {
    if (disposed) return;
    let r;
    try {
      r = await backend('CheckForUpdates');
    } catch (e) {
      r = { ok: false, error: String(e) };
    }
    if (!r.ok) console.warn(TAG, 'update check not started:', r.error);
    updatePolls = 0;
    pollUpdate();
  }

  async function pollUpdate() {
    clearTimeout(updateTimer);
    updateTimer = null;
    if (disposed) return;
    let r;
    try {
      r = await backend('GetUpdateStatus');
    } catch (e) {
      return;
    }
    if (disposed || !r.ok) return;
    if (r.running) {
      if (++updatePolls < UPDATE_MAX_POLLS) updateTimer = setTimeout(pollUpdate, UPDATE_POLL_MS);
      return;
    }
    if (r.state === 'error') console.warn(TAG, 'update check failed:', r.error);
    if (r.updated && r.version) offerRestart(r.version);
  }

  function offerRestart(version) {
    log('updated to', version);
    confirmDialog({
      title: `Daisy updated to v${version}`,
      description: 'Restart Steam to finish applying the update.',
      okText: 'Restart Steam',
      cancelText: 'Later',
      width: 520,
      height: 230,
      onOK: async () => {
        let r;
        try {
          r = await backend('RestartSteam');
        } catch (e) {
          r = { ok: false, error: String(e) };
        }
        if (!r.ok) notice("Couldn't restart Steam", sentence(r.error || 'Restart Steam yourself to finish the update.'));
      },
    });
  }

  async function start() {
    await waitFor(
      () => window.appStore?.m_mapApps?.size > 0 && window.appDetailsStore?.m_mapAppData && window.collectionStore && window.SteamClient?.Apps && overviewClass(),
      180000,
      'Steam library stores',
    );
    if (disposed) return;
    installPatches();
    await refresh();
    if (disposed) return;
    watchAccountPickers();
    fetchIcons();
    checkForUpdates(); // in the background: never holds up the library
  }

  function dispose() {
    if (disposed) return;
    disposed = true;
    if (window.__DAISY === self) window.__DAISY = null;
    clearTimeout(recheckTimer);
    stopPolling();
    stopJobPolling();
    unwatchAccountPickers();
    clearInterval(loginTimer);
    loginTimer = null;
    clearInterval(runtimeTimer);
    runtimeTimer = null;
    clearTimeout(updateTimer);
    updateTimer = null;
    for (const appid of [...games.keys()]) removeApp(appid);
    while (undo.length) undo.pop()();
    setAccounts({ adding: false }); // a settings panel still on screen re-renders as "Daisy isn't running"
  }

  // `keptAway`: SteamClient calls for synthetic ids that were answered here instead of by the native client.
  // `deduped`: library games left out because Steam already has them (see applyLibrary).
  const self = {
    start, dispose, refresh, games, appIdFor, productIdFor, poll, pollJobs, install, uninstall, startUpdate, accountsUI, checkForUpdates,
    keptAway: unknownCalls, deduped, ownedInSteam,
  };
  return self;
}

// ── Millennium settings panel ─────────────────────────────────────────────────────────────────────────────────────
//
// Millennium 3.x lists a plugin under "Plugin Settings" in its desktop sidebar (and as configurable on its Plugins
// page) when the plugin's default export resolves to `{ title, icon, content }`: the loader stores it in
// window.MILLENNIUM_SIDEBAR_NAVIGATION_PANELS[<plugin name>], and the sidebar renders `content` (with `titleView` as
// its header). Daisy's panel is Ubisoft account management. It reads the running instance (window.__DAISY) at render
// time, so a reloaded bundle's panel follows the new instance.

const h = (...a) => React.createElement(...a);

function UbisoftIcon() {
  return h(
    'svg',
    { xmlns: 'http://www.w3.org/2000/svg', viewBox: '0 0 36 36', width: '1em', height: '1em', fill: 'currentColor', className: 'SVGIcon_Button' },
    h('circle', { cx: 18, cy: 11.5, r: 6.5 }),
    h('path', { d: 'M5 31.5c0-7 5.8-11.5 13-11.5s13 4.5 13 11.5c0 .8-.7 1.5-1.5 1.5h-23C5.7 33 5 32.3 5 31.5z' }),
  );
}

// The panel is laid out for Millennium's narrow sidebar (≈280–350px), with its own markup rather than Steam's
// Field / DialogButton (those assume the wide Settings window: a long name and two buttons on one line push the last
// button out of the sidebar). Like Steam's friends list: one dark list, one ~48px row per account — square Ubisoft
// avatar, the name (ellipsis; "Default" under it on the default account) taking whatever width is left, then two fixed
// 28×28 icon buttons (★ set as default, 🗑 remove) in the same columns on every row. The styles are scoped under
// `.daisy-accts` (one <style> element, for hover / focus / disabled states inline styles can't express).
const PANEL_CSS = `
.daisy-accts{box-sizing:border-box;width:100%;max-width:100%;min-width:0;overflow:hidden;padding:2px 0 12px;color:#dcdedf;font-size:13px}
.daisy-accts *,.daisy-accts *::before,.daisy-accts *::after{box-sizing:border-box}
.daisy-accts__title{margin:4px 0 10px;color:#8b929a;font-size:11px;font-weight:700;letter-spacing:.08em;text-transform:uppercase}
.daisy-list{width:100%;min-width:0;overflow:hidden;border:1px solid rgba(255,255,255,.08);border-radius:4px;background:rgba(14,17,22,.55)}
.daisy-row{display:flex;align-items:center;gap:10px;width:100%;min-width:0;min-height:48px;padding:8px 8px 8px 10px;transition:background .12s}
.daisy-row+.daisy-row{border-top:1px solid rgba(255,255,255,.06)}
.daisy-row:hover{background:rgba(255,255,255,.045)}
.daisy-row__avatar{position:relative;flex:none;display:flex;align-items:center;justify-content:center;width:32px;height:32px;overflow:hidden;border-radius:2px;color:#fff;font-size:14px;font-weight:700;text-transform:uppercase;box-shadow:0 0 0 1px rgba(255,255,255,.08)}
.daisy-row__avatar img{position:absolute;inset:0;display:block;width:100%;height:100%;object-fit:cover}
.daisy-row__text{flex:1 1 auto;min-width:0}
.daisy-row__name{overflow:hidden;color:#fff;font-size:14px;font-weight:600;line-height:18px;white-space:nowrap;text-overflow:ellipsis}
.daisy-row__sub{color:#c9a85a;font-size:11px;font-weight:500;line-height:14px;letter-spacing:.02em}
.daisy-row__actions{flex:none;display:flex;gap:6px}
.daisy-icon{flex:none;display:flex;align-items:center;justify-content:center;width:28px;height:28px;margin:0;padding:0;border:1px solid rgba(255,255,255,.12);border-radius:3px;background:transparent;color:#8b929a;cursor:pointer;transition:background .12s,color .12s,border-color .12s}
.daisy-icon svg{display:block;width:15px;height:15px}
.daisy-icon:focus-visible{outline:2px solid rgba(26,159,255,.7);outline-offset:1px}
.daisy-icon--star:hover:not(:disabled){border-color:rgba(214,178,92,.6);background:rgba(214,178,92,.14);color:#e2c272}
.daisy-icon--star[aria-pressed=true]{border-color:rgba(214,178,92,.4);background:rgba(214,178,92,.14);color:#d6b25c;cursor:default}
.daisy-icon--remove{border-color:rgba(235,87,87,.34);background:rgba(217,65,55,.16);color:#f28b82}
.daisy-icon--remove:hover:not(:disabled){border-color:rgba(235,87,87,.75);background:rgba(217,65,55,.42);color:#fff}
.daisy-icon:disabled{opacity:.45;cursor:default}
.daisy-icon--star[aria-pressed=true]:disabled{opacity:1}
.daisy-add{display:flex;align-items:center;justify-content:center;gap:6px;width:100%;margin:10px 0 0;padding:6px 12px;border:none;border-radius:3px;background:linear-gradient(90deg,#1a9fff 0%,#1a6fd9 100%);color:#fff;font:inherit;font-size:13px;font-weight:600;line-height:18px;cursor:pointer;box-shadow:0 1px 4px rgba(0,0,0,.3);transition:filter .12s}
.daisy-add:hover:not(:disabled),.daisy-add:focus-visible{filter:brightness(1.15);outline:none}
.daisy-add:disabled{background:#3d4450;color:#8b929a;box-shadow:none;cursor:default}
.daisy-add__plus{font-size:16px;font-weight:400;line-height:1}
.daisy-accts__empty{padding:14px 12px;border:1px dashed rgba(255,255,255,.12);border-radius:4px;color:#8b929a;font-size:12px;text-align:center}
.daisy-accts__note{margin-top:10px;color:#8b929a;font-size:12px;line-height:17px;overflow-wrap:anywhere}
.daisy-accts__note--error{color:#f28b82}
.daisy-accts__title--next{margin-top:22px}
.daisy-row--setting .daisy-row__name{white-space:normal;overflow-wrap:anywhere}
.daisy-row--setting .daisy-row__sub{margin-top:2px;color:#8b929a;font-size:12px;font-weight:400;line-height:16px;letter-spacing:0}
.daisy-row--setting[aria-busy=true] .daisy-row__sub{color:#66c0f4}
.daisy-switch{flex:none;position:relative;width:40px;height:22px;margin:0;padding:0;border:1px solid rgba(255,255,255,.16);border-radius:11px;background:#3d4450;cursor:pointer;transition:background .15s,border-color .15s}
.daisy-switch::after{content:"";position:absolute;top:2px;left:2px;width:16px;height:16px;border-radius:50%;background:#c6d4df;box-shadow:0 1px 2px rgba(0,0,0,.45);transition:transform .15s,background .15s}
.daisy-switch[aria-checked=true]{border-color:#1a9fff;background:#1a9fff}
.daisy-switch[aria-checked=true]::after{transform:translateX(18px);background:#fff}
.daisy-switch:hover:not(:disabled){border-color:rgba(255,255,255,.4)}
.daisy-switch[aria-checked=true]:hover:not(:disabled){border-color:#66c0f4;background:#3aa9ff}
.daisy-switch:focus-visible{outline:2px solid rgba(26,159,255,.7);outline-offset:2px}
.daisy-switch:disabled{opacity:.5;cursor:default}
`;

const svg = (...children) =>
  h('svg', { viewBox: '0 0 24 24', fill: 'none', stroke: 'currentColor', strokeWidth: 2, strokeLinecap: 'round', strokeLinejoin: 'round', 'aria-hidden': 'true' }, ...children);
const StarIcon = ({ filled }) =>
  svg(h('path', { d: 'M12 3.2l2.7 5.5 6.1.9-4.4 4.3 1 6.1-5.4-2.9-5.4 2.9 1-6.1-4.4-4.3 6.1-.9z', fill: filled ? 'currentColor' : 'none' }));
const TrashIcon = () => svg(h('path', { d: 'M4 7h16M9.5 7V4.5h5V7M6 7l1 13h10l1-13M10 11v5.5M14 11v5.5' }));

/** A steady colour per account (from its profile id) for the initial shown until / unless its avatar loads. */
function avatarColor(profileId) {
  let n = 0;
  for (const ch of String(profileId)) n = (n * 31 + ch.charCodeAt(0)) >>> 0;
  const hue = n % 360;
  return `linear-gradient(135deg, hsl(${hue} 45% 42%), hsl(${(hue + 30) % 360} 50% 30%))`;
}

function PanelShell(...children) {
  return h('div', { className: 'daisy-accts' }, h('style', null, PANEL_CSS), ...children);
}

/** A section heading; `next` adds the gap above every heading but the first. */
const SectionTitle = (key, text, next) =>
  h('div', { key, className: 'daisy-accts__title' + (next ? ' daisy-accts__title--next' : '') }, text);

/** "Replace Ubisoft Connect": one list row (label, what it means now, a switch), and a note under it. It comes first
 *  in the panel: whether Daisy replaces Ubisoft Connect is what everything else depends on. */
function RuntimeSection({ rt }) {
  const s = rt.state;
  const busy = !!s.busy;
  // At rest the row is just the label and the switch; a status line shows only while the administrator step runs
  // (errors go in the note under the list).
  const sub = s.busy === 'approval' ? 'Waiting for administrator approval…' : s.busy === 'working' ? 'Updating…' : '';
  const note = s.error || s.problem || s.message || 'Changing this asks for administrator approval. Turning it off puts Ubisoft Connect back.';
  return [
    SectionTitle('rt-title', 'Ubisoft Connect', false),
    h(
      'div',
      { key: 'rt-list', className: 'daisy-list', role: 'list' },
      h(
        'div',
        { className: 'daisy-row daisy-row--setting', role: 'listitem', 'aria-busy': busy ? 'true' : 'false' },
        h(
          'div',
          { className: 'daisy-row__text' },
          h('div', { className: 'daisy-row__name', id: 'daisy-rt-label' }, 'Replace Ubisoft Connect'),
          sub && h('div', { className: 'daisy-row__sub', id: 'daisy-rt-sub', 'aria-live': 'polite' }, sub),
        ),
        h('button', {
          type: 'button',
          className: 'daisy-switch',
          role: 'switch',
          'aria-checked': s.active ? 'true' : 'false',
          'aria-labelledby': 'daisy-rt-label',
          'aria-describedby': sub ? 'daisy-rt-sub' : undefined,
          title: busy ? sub : s.active ? 'Turn off: use Ubisoft Connect again' : 'Turn on: Daisy replaces Ubisoft Connect',
          disabled: busy || !s.loaded || s.unavailable,
          onClick: rt.toggle,
        }),
      ),
    ),
    h('div', { key: 'rt-note', className: 'daisy-accts__note' + (s.error || s.problem ? ' daisy-accts__note--error' : ''), role: s.error ? 'alert' : undefined }, note),
  ];
}

/** The square avatar: the account's Ubisoft picture on a neutral tile (Ubisoft's default picture is transparent), or
 *  its initial on a colour of its own while there is none / it can't be shown. */
function AccountAvatar({ account: a, url }) {
  const [broken, setBroken] = React.useState(null);
  const initial = (String(a.display_name).trim().match(/[\p{L}\p{N}]/u) || ['?'])[0];
  const picture = url && broken !== url;
  return h(
    'div',
    { className: 'daisy-row__avatar', style: { background: picture ? '#2a2f38' : avatarColor(a.profile_id) }, 'aria-hidden': 'true' },
    picture ? h('img', { key: url, src: url, alt: '', draggable: false, onError: () => setBroken(url) }) : initial,
  );
}

function AccountRow({ account: a, busy, ui }) {
  return h(
    'div',
    { className: 'daisy-row', role: 'listitem' },
    h(AccountAvatar, { account: a, url: ui.avatar(a.profile_id) }),
    h(
      'div',
      { className: 'daisy-row__text' },
      h('div', { className: 'daisy-row__name', title: a.display_name }, a.display_name),
      a.default && h('div', { className: 'daisy-row__sub' }, 'Default'),
    ),
    h(
      'div',
      { className: 'daisy-row__actions' },
      h(
        'button',
        {
          type: 'button',
          className: 'daisy-icon daisy-icon--star',
          title: a.default ? 'Default account' : 'Set as default',
          'aria-label': a.default ? `${a.display_name} is the default account` : `Set ${a.display_name} as the default account`,
          'aria-pressed': a.default ? 'true' : 'false',
          disabled: a.default || busy,
          onClick: () => ui.setDefault(a.profile_id),
        },
        h(StarIcon, { filled: a.default }),
      ),
      h(
        'button',
        {
          type: 'button',
          className: 'daisy-icon daisy-icon--remove',
          title: 'Remove account',
          'aria-label': `Remove ${a.display_name}`,
          disabled: busy,
          onClick: () => ui.remove(a),
        },
        h(TrashIcon),
      ),
    ),
  );
}

function SettingsPanel() {
  // The running instance; none once Daisy is disabled or reloading (dispose() clears window.__DAISY).
  const daisy = window.__DAISY;
  const ui = daisy && daisy.accountsUI && !daisy.accountsUI.disposed ? daisy.accountsUI : null;
  const [, setTick] = React.useState(0);
  React.useEffect(() => {
    if (!ui) return undefined;
    const off = ui.subscribe(() => setTick((t) => t + 1));
    ui.load();
    if (ui.runtime) ui.runtime.load();
    return off;
  }, [ui]);
  if (!ui) {
    return PanelShell(
      SectionTitle('accts-title', 'Ubisoft accounts', false),
      h('div', { key: 'off', className: 'daisy-accts__empty' }, "Daisy isn't running. Enable the Daisy plugin to manage your Ubisoft accounts."),
    );
  }
  const acc = ui.state;
  return PanelShell(
    ...(ui.runtime ? RuntimeSection({ rt: ui.runtime }) : []),
    SectionTitle('accts-title', 'Ubisoft accounts', !!ui.runtime),
    acc.list.length
      ? h('div', { key: 'list', className: 'daisy-list', role: 'list' }, ...acc.list.map((a) => h(AccountRow, { key: a.profile_id, account: a, busy: acc.adding, ui })))
      : h('div', { key: 'none', className: 'daisy-accts__empty' }, 'No Ubisoft account is signed in yet.'),
    h(
      'button',
      { key: 'add', type: 'button', className: 'daisy-add', disabled: acc.adding, onClick: ui.add },
      acc.adding ? 'Waiting for the Ubisoft sign-in window…' : [h('span', { key: 'p', className: 'daisy-add__plus', 'aria-hidden': 'true' }, '+'), 'Add Ubisoft account'],
    ),
    h('div', { key: 'note', className: 'daisy-accts__note' }, acc.message || 'Games several of your accounts own get an account picker next to the gear on their page.'),
  );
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
  // Daisy's entry in Millennium's settings sidebar (Plugin Settings → Daisy).
  return {
    title: 'Daisy',
    titleView: h('div', null, 'Daisy'), // the panel's own headings say "Ubisoft Connect" / "Ubisoft accounts"
    icon: h(UbisoftIcon),
    content: h(SettingsPanel),
  };
};

Object.defineProperty(exports,"__esModule",{value:!0});return exports})({},window.MILLENNIUM_API,window.SP_REACT);return e};(async()=>{const e=PluginEntryPointMain();Object.assign(window.PLUGIN_LIST[pluginName],{...e,__millennium_internal_plugin_name_do_not_use_or_change__:pluginName});const t=await e.default();t&&void 0!==t.content&&void 0!==t.icon&&(window.MILLENNIUM_SIDEBAR_NAVIGATION_PANELS[pluginName]=t),MILLENNIUM_BACKEND_IPC.postMessage(1,{pluginName})})();
