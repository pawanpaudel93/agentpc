// agentpc: paste the Mac's clipboard into the VM from the browser viewer.
//
// Cmd+V on the VM's screen: noVNC would cancel that key press (so the browser never pastes)
// and pass Cmd to the VM as its Super/Windows key. This listener runs first (capture phase on
// window). It keeps the key from noVNC, turns the Cmd already pressed in the VM into a
// combination (a Ctrl tap) and releases it, so the VM doesn't open its Start or app menu,
// and lets the browser paste into a hidden text box. The text goes to agentpc, which puts it
// on the VM's clipboard over SSH, and then Shift+Insert is pressed in the VM: unlike Ctrl+V,
// it pastes in Linux terminals too (they read the PRIMARY selection, which agentpc also sets),
// where Ctrl+V means something else (bash: insert next key literally; vim: block select).
// The Paste button opens a box that does the same, for when a browser won't hand over a paste.
//
// A macOS VM has its own Cmd key: there the paste ends with Cmd+V and no shortcut is changed.
//
// In other VMs, a few Cmd shortcuts act as their Ctrl versions in the VM, so Mac habits work there: Cmd+A,
// X, Z, Shift+Z, F and S. Cmd+C presses Ctrl+Insert, which copies in apps and terminals alike,
// where Ctrl+C would stop the running program. Other Cmd keys still reach the VM as Windows/
// Super shortcuts. Cmd+W, T, N, Q and Tab belong to the browser and the Mac and never get here.
//
// Right-click on the VM's screen, only once switched on in the Paste panel (off by default,
// remembered per browser; Chromium browsers, once the page may read the clipboard): the VM's
// own Paste reads the VM's clipboard, so the right-click is held back while the Mac's
// clipboard is read and, if it changed since the page last saw it, sent to the VM. Then the
// click goes on to noVNC. It is opt-in because a right-click meant for something else would
// still hand the Mac clipboard (say, a password just copied) to whatever runs in the VM.
// Firefox and Safari ask on every read, so there it is not offered.
import UI from './app/ui.js';
import KeyTable from './core/input/keysym.js';
import { isMac } from './core/util/browser.js';

const params = new URLSearchParams(location.hash.slice(1));
const port = params.get('port') || '';
const password = params.get('password') || '';
const macGuest = params.get('os') === 'macos';
const LIMIT = 1 << 20; // ops::PASTE_LIMIT

const style = document.createElement('style');
style.textContent = `
#agentpc_paste_catcher { position: fixed; top: 0; left: 0; width: 1px; height: 1px;
  opacity: 0; border: 0; padding: 0; resize: none; pointer-events: none; }
#agentpc_paste_button { position: fixed; right: 12px; bottom: 12px; z-index: 10000;
  font: 13px system-ui, sans-serif; padding: 6px 12px; border-radius: 6px; cursor: pointer;
  border: 1px solid #8888; background: #222d; color: #fff; }
#agentpc_paste_panel { position: fixed; right: 12px; bottom: 52px; z-index: 10000; width: 360px;
  max-width: calc(100vw - 24px); display: none; flex-direction: column; gap: 8px; padding: 12px;
  border-radius: 8px; background: #222; color: #fff; font: 13px system-ui, sans-serif;
  box-shadow: 0 4px 16px #0008; }
#agentpc_paste_panel.open { display: flex; }
#agentpc_paste_panel textarea { height: 120px; resize: vertical; font: 12px ui-monospace, monospace; }
#agentpc_paste_panel .row { display: flex; gap: 8px; justify-content: flex-end; }
#agentpc_paste_panel label { display: flex; gap: 6px; align-items: flex-start; }
#agentpc_paste_panel button { padding: 4px 12px; border-radius: 4px; cursor: pointer; }
#agentpc_paste_toast { position: fixed; left: 50%; bottom: 12px; transform: translateX(-50%);
  z-index: 10001; max-width: calc(100vw - 24px); padding: 8px 14px; border-radius: 6px;
  background: #222e; color: #fff; font: 13px system-ui, sans-serif; display: none; }
#agentpc_paste_toast.show { display: block; }
#agentpc_paste_toast.error { background: #a11e; }
`;
document.head.appendChild(style);

const catcher = document.createElement('textarea');
catcher.id = 'agentpc_paste_catcher';
catcher.tabIndex = -1;
catcher.setAttribute('aria-hidden', 'true');

const toast = document.createElement('div');
toast.id = 'agentpc_paste_toast';
toast.setAttribute('role', 'status');

const button = document.createElement('button');
button.id = 'agentpc_paste_button';
button.type = 'button';
button.textContent = 'Paste';
button.title = 'Paste text into the VM' + (isMac() ? ' (or press Cmd+V on its screen)' : '');

const panel = document.createElement('div');
panel.id = 'agentpc_paste_panel';
const box = document.createElement('textarea');
box.placeholder = 'Paste or type the text here, then Paste into VM.';
box.setAttribute('aria-label', 'Text to paste into the VM');
const row = document.createElement('div');
row.className = 'row';
const cancel = document.createElement('button');
cancel.type = 'button';
cancel.textContent = 'Cancel';
const send = document.createElement('button');
send.type = 'button';
send.textContent = 'Paste into VM';
row.append(cancel, send);
const syncLabel = document.createElement('label');
syncLabel.hidden = true; // shown where the browser can grant clipboard reads (Chromium)
const sync = document.createElement('input');
sync.type = 'checkbox';
syncLabel.append(sync, 'Also send the Mac clipboard to the VM when I right-click its screen');
panel.append(box, syncLabel, row);

document.body.append(catcher, toast, panel, button);

let toastTimer = 0;
function show(text, error = false) {
    clearTimeout(toastTimer);
    toast.textContent = text;
    toast.className = 'show' + (error ? ' error' : '');
    toastTimer = setTimeout(hide, error ? 8000 : 4000);
}
function hide() {
    clearTimeout(toastTimer);
    toast.className = '';
}

// Whether keyboard focus is on the VM's screen (not on noVNC's settings or this box).
function onScreen() {
    const screen = document.getElementById('noVNC_container');
    return Boolean(UI.rfb && screen && screen.contains(document.activeElement));
}

// The Mac clipboard text the page last saw (read when it loaded, sent with Cmd+V or on a
// right-click). A right-click resends only when the Mac clipboard differs, so text copied
// inside the VM stays there until something new is copied on the Mac.
let macSeen = null;

let busy = false;
// Put text on the VM's clipboard. 'ok', 'refused' (nothing sent: empty, too big or another
// paste running) or 'failed' (sent, and the VM didn't take it); problems show in the toast.
async function sendToVm(text) {
    if (busy) {
        return 'refused';
    }
    if (!text) {
        show('There is no text to paste.', true);
        return 'refused';
    }
    if (new TextEncoder().encode(text).length > LIMIT) {
        show('That text is over 1 MiB; upload it as a file instead.', true);
        return 'refused';
    }
    busy = true;
    const slow = setTimeout(() => show('Sending the clipboard to the VM…'), 400);
    try {
        const reply = await fetch('.agentpc-paste', {
            method: 'POST',
            cache: 'no-store',
            headers: {
                'Content-Type': 'text/plain;charset=utf-8',
                'X-Agentpc-Port': port,
                'X-Agentpc-Password': password,
            },
            body: text,
        });
        const said = await reply.text();
        if (!reply.ok) {
            throw new Error(said || `the viewer answered ${reply.status}`);
        }
        hide();
        return 'ok';
    } catch (err) {
        show(`Paste failed: ${err.message}`, true);
        return 'failed';
    } finally {
        clearTimeout(slow);
        busy = false;
    }
}

async function pasteIntoVm(text, fromMac = false) {
    if ((await sendToVm(text)) !== 'ok') {
        return;
    }
    if (fromMac) {
        macSeen = text;
    }
    const rfb = UI.rfb;
    if (!rfb) {
        show('Paste failed: the viewer is not connected to the VM', true);
        return;
    }
    rfb.focus();
    if (macGuest) {
        // Cmd as noVNC sends it from a Mac keyboard.
        rfb.sendKey(KeyTable.XK_Alt_L, 'MetaLeft', true);
        rfb.sendKey(KeyTable.XK_v, 'KeyV');
        rfb.sendKey(KeyTable.XK_Alt_L, 'MetaLeft', false);
        return;
    }
    rfb.sendKey(KeyTable.XK_Shift_L, 'ShiftLeft', true);
    rfb.sendKey(KeyTable.XK_Insert, 'Insert');
    rfb.sendKey(KeyTable.XK_Shift_L, 'ShiftLeft', false);
}

// Cmd shortcuts that become Ctrl ones in the VM: the key code and the key the VM gets.
const CMD_AS_CTRL = {
    KeyA: [KeyTable.XK_a, 'KeyA'],
    KeyC: [KeyTable.XK_Insert, 'Insert'],
    KeyF: [KeyTable.XK_f, 'KeyF'],
    KeyS: [KeyTable.XK_s, 'KeyS'],
    KeyX: [KeyTable.XK_x, 'KeyX'],
    KeyZ: [KeyTable.XK_z, 'KeyZ'],
};

// Cmd reached the VM as its Super/Windows key (noVNC sent it when Cmd went down); a lone press
// and release there opens a menu. A Ctrl tap makes it a combination, and releasing it now
// keeps what follows free of it. noVNC releases it again when Cmd comes up.
function releaseCmdInVm(rfb) {
    if (!macGuest) {
        rfb.sendKey(KeyTable.XK_Control_L, 'ControlLeft', true);
        rfb.sendKey(KeyTable.XK_Control_L, 'ControlLeft', false);
    }
    rfb.sendKey(KeyTable.XK_Alt_L, 'MetaLeft', false);
    rfb.sendKey(macGuest ? KeyTable.XK_Alt_L : KeyTable.XK_Super_L, 'MetaRight', false);
}

// Whether this Cmd press already ran a paste or a Ctrl shortcut. The VM no longer holds its
// Super key then, so any other key pressed before Cmd comes up would arrive bare: it is dropped.
let cmdUsed = false;

let waiting = false;
let waitTimer = 0;
window.addEventListener('keydown', (e) => {
    if (e.code === 'MetaLeft' || e.code === 'MetaRight') {
        cmdUsed = false;
        return;
    }
    if (!isMac() || !e.metaKey || e.ctrlKey || e.altKey || !onScreen()) {
        return;
    }
    const rfb = UI.rfb;
    if (e.code === 'KeyV' && !e.shiftKey) {
        // Keep it from noVNC, which would cancel the browser's paste. Not preventDefault: the
        // paste is the default action, and it goes to whatever has focus once this returns.
        e.stopImmediatePropagation();
        releaseCmdInVm(rfb);
        cmdUsed = true;
        catcher.value = '';
        catcher.focus();
        waiting = true;
        clearTimeout(waitTimer);
        waitTimer = setTimeout(() => {
            if (waiting) {
                waiting = false;
                UI.rfb?.focus();
                show('The browser gave no text to paste. Use the Paste button instead.', true);
            }
        }, 1000);
        return;
    }
    const target = macGuest ? undefined : CMD_AS_CTRL[e.code];
    if (target && (!e.shiftKey || e.code === 'KeyZ')) {
        // The browser's own Cmd shortcut (find, save page, select all) must not run either.
        e.stopImmediatePropagation();
        e.preventDefault();
        releaseCmdInVm(rfb);
        cmdUsed = true;
        // noVNC sends any key pressed while Cmd is down as a press and release at once, Shift
        // included, so the VM doesn't hold Shift for Cmd+Shift+Z: press it here.
        if (e.shiftKey) {
            rfb.sendKey(KeyTable.XK_Shift_L, 'ShiftLeft', true);
        }
        rfb.sendKey(KeyTable.XK_Control_L, 'ControlLeft', true);
        rfb.sendKey(target[0], target[1]);
        rfb.sendKey(KeyTable.XK_Control_L, 'ControlLeft', false);
        if (e.shiftKey) {
            rfb.sendKey(KeyTable.XK_Shift_L, 'ShiftLeft', false);
        }
        return;
    }
    if (cmdUsed) {
        e.stopImmediatePropagation();
        e.preventDefault();
    }
}, true);
window.addEventListener('blur', () => {
    cmdUsed = false;
});

catcher.addEventListener('paste', (e) => {
    e.preventDefault();
    if (!waiting) {
        return;
    }
    waiting = false;
    clearTimeout(waitTimer);
    UI.rfb?.focus();
    const text = e.clipboardData ? e.clipboardData.getData('text/plain') : '';
    if (!text) {
        show('The Mac clipboard holds no text.', true);
        return;
    }
    pasteIntoVm(text, true);
});

// --- Right-click: bring the Mac clipboard along -------------------------------------------
const RIGHT_WAIT_MS = 4000; // a slow VM never holds the click longer than this
const SYNC_KEY = 'agentpc.rightClickSync';
let clipboardRead = 'off'; // 'off' (not offered), 'prompt' (the browser will ask) or 'granted'
let rightSync = false; // the user's switch in the Paste panel
try {
    rightSync = localStorage.getItem(SYNC_KEY) === 'on';
} catch {
    // Storage blocked: the switch starts off and isn't remembered.
}
sync.checked = rightSync;

// What the Mac clipboard holds now becomes "already seen", so only a later copy is sent.
async function readBaseline() {
    try {
        macSeen = await navigator.clipboard.readText();
    } catch {
        // Not focused, or not allowed: the first right-click then sends what is there.
    }
}
sync.addEventListener('change', () => {
    rightSync = sync.checked;
    try {
        localStorage.setItem(SYNC_KEY, rightSync ? 'on' : 'off');
    } catch {
        // Not remembered; it still applies to this page.
    }
    if (rightSync) {
        readBaseline(); // within the click, so the browser asks for permission now if it must
    }
});

async function watchClipboardPermission() {
    let status;
    try {
        // Only Chromium knows this permission; Firefox and Safari throw, and stay 'off'.
        status = await navigator.permissions.query({ name: 'clipboard-read' });
    } catch {
        return;
    }
    const update = () => {
        clipboardRead = status.state === 'denied' ? 'off' : status.state;
    };
    status.addEventListener('change', update);
    update();
    syncLabel.hidden = false;
    if (rightSync && status.state === 'granted') {
        readBaseline();
    }
}
if (navigator.clipboard && navigator.clipboard.readText && navigator.permissions) {
    watchClipboardPermission();
}

let refreshing = null;
// Read the Mac clipboard and send it to the VM if it changed. Never rejects.
function refreshFromMac() {
    if (!refreshing) {
        refreshing = (async () => {
            let text;
            try {
                text = await navigator.clipboard.readText();
            } catch {
                return; // refused, or no text on the clipboard
            }
            if (!text || text === macSeen) {
                return;
            }
            // A Cmd+V still on its way (seconds on Windows) is waited for, not skipped; the
            // click itself goes on after RIGHT_WAIT_MS whatever happens here.
            while (busy) {
                await new Promise((r) => setTimeout(r, 100));
            }
            if (text === macSeen) {
                return;
            }
            const sent = await sendToVm(text);
            if (sent === 'ok' || sent === 'refused') {
                macSeen = text; // a refused text (too big) isn't retried on every click
            }
        })().finally(() => {
            refreshing = null;
        });
    }
    return refreshing;
}

function onVmCanvas(e) {
    const screen = document.getElementById('noVNC_container');
    return Boolean(UI.rfb && !UI.rfb.viewOnly && screen && e.target instanceof HTMLCanvasElement &&
        screen.contains(e.target));
}

// A held right-click: its press and, if it came meanwhile, its release.
let held = null;
function replay(target, type, from, buttons) {
    target.dispatchEvent(new MouseEvent(type, {
        bubbles: true, cancelable: true, view: window, button: 2, buttons,
        clientX: from.clientX, clientY: from.clientY, screenX: from.screenX, screenY: from.screenY,
        ctrlKey: from.ctrlKey, shiftKey: from.shiftKey, altKey: from.altKey, metaKey: from.metaKey,
    }));
}
function release() {
    const h = held;
    if (!h) {
        return;
    }
    held = null;
    replay(h.target, 'mousedown', h.down, 2);
    if (h.up) {
        replay(h.target, 'mouseup', h.up, 0);
    }
}
function swallow(e) {
    e.stopImmediatePropagation();
    e.preventDefault();
}

window.addEventListener('mousedown', (e) => {
    // Our own replayed events are untrusted and go straight on to noVNC.
    if (!e.isTrusted || e.button !== 2 || !rightSync || clipboardRead === 'off' || !onVmCanvas(e)) {
        return;
    }
    if (held) {
        swallow(e);
        return;
    }
    if (clipboardRead === 'prompt') {
        // The browser asks first: let this click through as it is, and send the text once
        // the question is answered.
        refreshFromMac();
        return;
    }
    swallow(e);
    held = { target: e.target, down: e, up: null };
    const timer = setTimeout(release, RIGHT_WAIT_MS);
    refreshFromMac().finally(() => {
        clearTimeout(timer);
        release();
    });
}, true);
window.addEventListener('mouseup', (e) => {
    if (held && e.isTrusted && e.button === 2) {
        swallow(e);
        held.up = e;
    }
}, true);
// noVNC sends the button state with every move, which would press the held button early.
window.addEventListener('mousemove', (e) => {
    if (held && e.isTrusted) {
        swallow(e);
    }
}, true);

function closePanel() {
    panel.classList.remove('open');
    box.value = '';
    UI.rfb?.focus();
}
button.addEventListener('click', () => {
    if (panel.classList.toggle('open')) {
        box.focus();
    } else {
        closePanel();
    }
});
cancel.addEventListener('click', closePanel);
send.addEventListener('click', () => {
    const text = box.value;
    closePanel();
    pasteIntoVm(text);
});
box.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') {
        closePanel();
    }
});
