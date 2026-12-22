// arch-tracker KWin script: reports window state to the arch-tracker daemon over D-Bus.
// Loaded at runtime by the daemon (org.kde.kwin.Scripting.loadScript); nothing is written to kwinrc.

var SERVICE = "dev.archtracker.Daemon";
var PATH = "/dev/archtracker/KWin";
var IFACE = "dev.archtracker.KWin1";

// Clawd's own window (it grows with his list): nothing of yours.
function own(w) {
    return String(w.resourceClass || "") === "arch-tracker";
}

function relevant(w) {
    return w && !own(w) && w.managed && !w.deleted && !w.popupWindow && !w.tooltip && !w.notification &&
        !w.criticalNotification && !w.onScreenDisplay && !w.dndIcon && !w.outline && !w.inputMethod;
}

function info(w) {
    var g = w.frameGeometry;
    return {
        id: String(w.internalId),
        pid: w.pid || 0,
        cls: String(w.resourceClass || ""),
        name: String(w.resourceName || ""),
        df: String(w.desktopFileName || ""),
        cap: String(w.caption || ""),
        min: !!w.minimized,
        hidden: !!w.hidden,
        x: Math.round(g.x), y: Math.round(g.y), w: Math.round(g.width), h: Math.round(g.height),
        desks: (w.desktops || []).map(function (d) { return String(d.id); }),
        all_desks: !!w.onAllDesktops,
        acts: (w.activities || []).map(function (a) { return String(a); }),
        out: w.output ? String(w.output.name) : "",
        fs: !!w.fullScreen,
        skip: !!w.skipTaskbar,
        normal: !!w.normalWindow,
        dialog: !!w.dialog,
        utility: !!w.utility,
        special: !!w.specialWindow,
        dock: !!w.dock,
        desktop_win: !!w.desktopWindow,
        tf: w.transientFor ? String(w.transientFor.internalId) : null
    };
}

function send() {
    var wins = [];
    var so = workspace.stackingOrder;
    for (var i = 0; i < so.length; i++) {
        if (relevant(so[i])) wins.push(info(so[i]));
    }
    var a = workspace.activeWindow;
    var snap = {
        active: a ? String(a.internalId) : null,
        desktop: workspace.currentDesktop ? String(workspace.currentDesktop.id) : "",
        activity: String(workspace.currentActivity || ""),
        screens: (workspace.screens || []).map(function (s) {
            var g = s.geometry;
            return { name: String(s.name), x: g.x, y: g.y, w: g.width, h: g.height };
        }),
        windows: wins
    };
    callDBus(SERVICE, PATH, IFACE, "Snapshot", JSON.stringify(snap));
}

var timer = new QTimer();
timer.singleShot = true;
timer.interval = 150;
timer.timeout.connect(send);

function schedule() {
    if (!timer.active) timer.start();
}

// A title without the marks before it: agents turn and blink them every second ("[ ! ] Action
// Required", a spinner), which says nothing new.
function bare(title) {
    var i = 0;
    for (; i < title.length; i++) {
        var c = title.charCodeAt(i);
        var ascii = c < 128 && !(c >= 48 && c <= 57 || c >= 65 && c <= 90 || c >= 97 && c <= 122);
        if (!ascii && !(c >= 0x2000 && c <= 0x2bff) && c !== 0xb7) break;
    }
    return title.slice(i);
}

// Titles that keep changing (a clock, a percentage) are told ten times at once, then every 5 s.
var titles = 10;
var refill = new QTimer();
refill.interval = 5000;
refill.timeout.connect(function () {
    if (owed) {
        owed = false;
        titles--;
        schedule();
    }
    if (++titles >= 10) refill.stop();
});
var owed = false;

function retitled() {
    if (titles > 0) {
        titles--;
        schedule();
    } else {
        owed = true;
    }
    if (!refill.active) refill.start();
}

function watch(w) {
    if (!w || own(w)) return;
    var told = bare(String(w.caption || ""));
    w.captionChanged.connect(function () {
        var now = bare(String(w.caption || ""));
        if (now === told) return;
        told = now;
        retitled();
    });
    w.minimizedChanged.connect(schedule);
    w.desktopsChanged.connect(schedule);
    w.activitiesChanged.connect(schedule);
    w.outputChanged.connect(schedule);
    w.fullScreenChanged.connect(schedule);
    w.hiddenChanged.connect(schedule);
    w.stackingOrderChanged.connect(schedule);
    w.desktopFileNameChanged.connect(schedule);
    w.windowClassChanged.connect(schedule);
    w.interactiveMoveResizeFinished.connect(schedule);
    w.frameGeometryChanged.connect(function () {
        if (!(w.move || w.resize)) schedule();
    });
}

workspace.windowList().forEach(watch);
workspace.windowAdded.connect(function (w) { watch(w); if (relevant(w)) schedule(); });
workspace.windowRemoved.connect(function (w) { if (!w || !own(w)) schedule(); });
workspace.windowActivated.connect(send);
workspace.currentDesktopChanged.connect(schedule);
workspace.currentActivityChanged.connect(schedule);
workspace.screensChanged.connect(schedule);

// Re-sync every minute so a restarted daemon is never stale for long.
var keepalive = new QTimer();
keepalive.interval = 60000;
keepalive.timeout.connect(send);
keepalive.start();

send();
