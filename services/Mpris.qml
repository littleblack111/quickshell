pragma Singleton
// pragma ComponentBehavior: Bound

// From https://git.outfoxxed.me/outfoxxed/nixnew
// It does not have a license, but the author is okay with redistribution.

import QtQml.Models
import QtQuick
import Quickshell
import Quickshell.Io
import Quickshell.Services.Mpris

import qs.config
import core

/**
 * A service that provides easy access to the active Mpris player.
 */
Singleton {
	id: root
	property MprisPlayer trackedPlayer: null
	property MprisPlayer activePlayer: root.preferredPlayer() ?? (root.isSelectablePlayer(root.trackedPlayer) ? root.trackedPlayer : root.fallbackPlayer())
	property bool isScratching: false
	property real scratchPos: 0
	property real _pendingDelta: 0
	property MprisPlayer _scratchPlayer: null
	property double _lastScratchMs: 0
	property real _scrollRate: 0
	property int _skipPhase: 0
	property MprisPlayer _skipPlayer: null
	property bool _skipPaused: false
	property bool _skipAdvanced: false
	property bool _skipResumed: false
	property double _skipStartMs: 0
	signal trackChanged(reverse: bool)
	signal scratched(direction: real, speed: real)

	property bool __reverse: false

	property var activeTrack

	Component.onCompleted: DiscScratch.set_target(activePlayer?.desktopEntry ?? "", activePlayer?.identity ?? "")

	Timer {
		id: seekDebounceTimer
		interval: 65
		repeat: false
		onTriggered: {
			const p = root._scratchPlayer ?? root.activePlayer;
			if (p?.canSeek) {
				if (p.positionSupported) {
					p.position = root.scratchPos;
				} else if (root._pendingDelta !== 0) {
					p.seek(root._pendingDelta);
				}
			}
			root._pendingDelta = 0;
			scratchReleaseTimer.restart();
		}
	}

	Timer {
		id: scratchReleaseTimer
		interval: 410
		repeat: false
		onTriggered: {
			(root._scratchPlayer ?? root.activePlayer)?.positionChanged();
			root._lastScratchMs = 0;
			root._scrollRate = 0;
			root.isScratching = false;
			root._scratchPlayer = null;
		}
	}

	Timer {
		id: scratchSkipTimer
		interval: 10
		repeat: true
		onTriggered: root.pollScratchSkip()
	}

	Timer {
		running: root.activePlayer?.playbackState == MprisPlaybackState.Playing && root.activePlayer?.positionSupported
		interval: 1000
		repeat: true
		onTriggered: root.activePlayer.positionChanged()
	}

	Instantiator {
		model: Mpris.players

		Connections {
			required property MprisPlayer modelData
			target: modelData

			Component.onDestruction: {
				if (root.isSelectablePlayer(modelData) && root.trackedPlayer === modelData)
					root.trackedPlayer = null;
			}

			function onPostTrackChanged() {
				if (!root.isSelectablePlayer(modelData))
					return;
				if (root.trackedPlayer !== modelData)
					root.trackedPlayer = modelData;
			}

			function onPlaybackStateChanged() {
				if (!root.isSelectablePlayer(modelData))
					return;
				if (root.trackedPlayer !== modelData)
					root.trackedPlayer = modelData;
			}
		}
	}

	Connections {
		target: activePlayer

		function onPostTrackChanged() {
			root.updateTrack();
		}

		function onTrackArtUrlChanged() {
			// console.log("arturl:", activePlayer.trackArtUrl)
			// root.updateTrack();
			if (root.activePlayer.uniqueId == root.activeTrack.uniqueId && root.activePlayer.trackArtUrl != root.activeTrack.artUrl) {
				// cantata likes to send cover updates *BEFORE* updating the track info.
				// as such, art url changes shouldn't be able to break the reverse animation
				const r = root.__reverse;
				root.updateTrack();
				root.__reverse = r;
			}
		}
		// not working https://github.com/quickshell-mirror/quickshell/issues/111
		// function onEntered() {
		// }
	}

	onActivePlayerChanged: {
		if (root._skipPhase !== 0)
			root.finishScratchSkip();
		const prev = root._scratchPlayer;
		if (prev && prev !== activePlayer && root._pendingDelta !== 0 && prev.canSeek && Mpris.players.values.includes(prev)) {
			if (prev.positionSupported)
				prev.position = root.scratchPos;
			else
				prev.seek(root._pendingDelta);
		}
		seekDebounceTimer.stop();
		scratchReleaseTimer.stop();
		root.isScratching = false;
		root._pendingDelta = 0;
		root._scratchPlayer = null;
		root._lastScratchMs = 0;
		root._scrollRate = 0;
		DiscScratch.set_target(activePlayer?.desktopEntry ?? "", activePlayer?.identity ?? "");
		this.updateTrack();
	}

	function playerInstance(player: MprisPlayer): string {
		const prefix = "org.mpris.MediaPlayer2.";
		const name = player?.dbusName ?? "";
		return name.startsWith(prefix) ? name.slice(prefix.length) : name;
	}

	function isSelectablePlayer(player: MprisPlayer): bool {
		return player != null && root.playerInstance(player) !== "playerctld";
	}

	function matchesPlayer(player: MprisPlayer, selector: string): bool {
		if (selector === "%any")
			return true;
		const instance = root.playerInstance(player);
		return selector === instance || (instance.startsWith(selector) && instance.length > selector.length && instance[selector.length] === ".");
	}

	function preferredPlayer(): MprisPlayer {
		const selector = (Bar.preferedPlayer ?? "").trim();
		if (selector === "")
			return null;
		return Mpris.players.values.find(p => root.isSelectablePlayer(p) && (root.matchesPlayer(p, selector) || p.desktopEntry === selector)) ?? null;
	}

	function setPreferredPlayer(player: MprisPlayer) {
		if (root.isSelectablePlayer(player))
			Bar.preferedPlayer = root.playerInstance(player).split(".")[0];
	}

	function orderedPlayers() {
		const players = Mpris.players.values.filter(p => root.isSelectablePlayer(p));
		if (root.isSelectablePlayer(root.activePlayer)) {
			const idx = players.indexOf(root.activePlayer);
			if (idx > 0) {
				players.splice(idx, 1);
				players.unshift(root.activePlayer);
			}
		}
		return players;
	}

	function fallbackPlayer(): MprisPlayer {
		const players = Mpris.players.values.filter(p => root.isSelectablePlayer(p));
		const proxy = Mpris.players.values.find(p => root.playerInstance(p) === "playerctld");
		if (proxy && (proxy.desktopEntry !== "" || proxy.identity !== "")) {
			const active = players.find(p => p.desktopEntry === proxy.desktopEntry && p.identity === proxy.identity);
			if (active)
				return active;
		}
		const playing = players.find(p => p.isPlaying);
		if (playing)
			return playing;
		players.sort((a, b) => root.playerInstance(a) < root.playerInstance(b) ? -1 : root.playerInstance(a) > root.playerInstance(b) ? 1 : 0);
		return players[0] ?? null;
	}

	function resolvePlayer(selector: string): MprisPlayer {
		const spec = (selector ?? "").trim();
		if (spec === "")
			return root.isSelectablePlayer(root.activePlayer) ? root.activePlayer : null;
		const players = root.orderedPlayers();
		for (const raw of spec.split(",")) {
			const name = raw.trim();
			if (name === "")
				continue;
			const match = players.find(p => root.matchesPlayer(p, name));
			if (match)
				return match;
		}
		return null;
	}

	function scratchSeek(delta: real, intensity: real, playerSelector = "") {
		const p = root.resolvePlayer(playerSelector);
		if (!p?.canSeek || !Number.isFinite(delta) || delta === 0)
			return;
		if (p !== root.activePlayer)
			root.setActivePlayer(p);
		else
			root.setPreferredPlayer(p);
		const now = Date.now();
		const dt = Math.max(15, now - root._lastScratchMs);
		if (!root.isScratching || root._lastScratchMs === 0 || dt > 500) {
			root._scrollRate = Math.abs(delta) / 0.45;
		} else {
			const instRate = Math.abs(delta) / (dt / 1000.0);
			root._scrollRate = root._scrollRate * 0.45 + instRate * 0.55;
		}
		root._lastScratchMs = now;
		const computedSpeed = Math.min(3.0, Math.max(0.25, Math.sqrt(root._scrollRate / 11.0)));
		const speed = intensity > 0 ? Math.min(3.0, Math.max(0.25, intensity)) : computedSpeed;
		const dir = delta > 0 ? 1.0 : -1.0;
		if (p.isPlaying || p.playbackState === MprisPlaybackState.Playing) {
			DiscScratch.scratch(dir, speed);
		}
		const base = root.isScratching ? root.scratchPos : (p.positionSupported ? p.position : 0);
		const target = p.positionSupported ? Math.max(0, Math.min(p.length || Infinity, base + delta)) : base + delta;
		root.isScratching = true;
		root._scratchPlayer = p;
		root.scratchPos = target;
		root._pendingDelta += delta;
		root.scratched(dir, speed);
		scratchReleaseTimer.interval = Math.round(300 + Math.min(180, speed * 70));
		scratchReleaseTimer.stop();
		seekDebounceTimer.restart();
	}

	function scratchSetPosition(position: real, playerSelector = "") {
		const p = root.resolvePlayer(playerSelector);
		if (!p?.canSeek || !p.positionSupported || !Number.isFinite(position))
			return;
		if (p !== root.activePlayer)
			root.setActivePlayer(p);
		else
			root.setPreferredPlayer(p);
		const clamped = Math.max(0, Math.min(p.length || Infinity, position));
		const cur = root.isScratching ? root.scratchPos : p.position;
		const delta = clamped - cur;
		if (Math.abs(delta) < 0.01)
			return;
		root.scratchSeek(delta, 0, playerSelector);
	}

	function scratchNext() {
		const p = root.activePlayer;
		if (!p || root._skipPhase !== 0)
			return;
		const playing = p.isPlaying || p.playbackState === MprisPlaybackState.Playing;
		const speed = 1.5;
		root._skipPlayer = p;
		root._skipPhase = 1;
		root._skipPaused = false;
		root._skipAdvanced = false;
		root._skipResumed = false;
		root._skipStartMs = Date.now();
		root.scratched(1.0, speed);
		if (!playing) {
			root.finishScratchSkip();
			return;
		}
		seekDebounceTimer.stop();
		scratchReleaseTimer.stop();
		root._pendingDelta = 0;
		root._lastScratchMs = 0;
		root._scrollRate = 0;
		root.isScratching = true;
		root._scratchPlayer = p;
		root.scratchPos = p.length > 0 ? p.length : (p.position ?? 0);
		DiscScratch.scratch(1.0, speed);
		scratchSkipTimer.restart();
	}

	function pollScratchSkip() {
		const active = DiscScratch.is_scratching();
		if (root._skipPhase === 1) {
			if (active) {
				root._skipPhase = 2;
				if (root._skipPlayer?.canPause) {
					root._skipPaused = true;
					root._skipPlayer.pause();
					root._skipPlayer.next();
					root._skipPlayer.pause();
					root._skipAdvanced = true;
				}
			} else if (Date.now() - root._skipStartMs >= 80) {
				root.finishScratchSkip();
			}
			return;
		}
		if (root._skipPhase !== 2)
			return;
		const p = root._skipPlayer;
		if (root._skipPaused && root._skipAdvanced && !root._skipResumed && p === root.activePlayer && DiscScratch.is_releasing()) {
			root._skipResumed = true;
			p.play();
		}
		if (!active || Date.now() - root._skipStartMs > 1600)
			root.finishScratchSkip();
	}

	function finishScratchSkip() {
		scratchSkipTimer.stop();
		const p = root._skipPlayer;
		const paused = root._skipPaused;
		const advanced = root._skipAdvanced;
		const resumed = root._skipResumed;
		root._skipPhase = 0;
		root._skipPlayer = null;
		root._skipPaused = false;
		root._skipAdvanced = false;
		root._skipResumed = false;
		root.isScratching = false;
		root._scratchPlayer = null;
		root.scratchPos = 0;
		if (!p || p !== root.activePlayer) {
			if (paused && !resumed && p && Mpris.players.values.includes(p))
				p.play();
			return;
		}
		root.__reverse = false;
		if (!advanced)
			p.next();
		if (paused && !resumed)
			p.play();
	}

	function updateTrack() {
		// console.log(`update: ${this.activePlayer?.trackTitle ?? ""} : ${this.activePlayer?.trackArtists}`);
		this.activeTrack = {
			uniqueId: this.activePlayer?.uniqueId ?? 0,
			artUrl: this.activePlayer?.trackArtUrl ?? "",
			title: this.activePlayer?.trackTitle || qsTr("Unknown Title"),
			artist: this.activePlayer?.trackArtist || qsTr("Unknown Artist"),
			album: this.activePlayer?.trackAlbum || qsTr("Unknown Album"),
			position: this.activePlayer?.position ?? 0,
			length: this.activePlayer?.length ?? 0
		};

		this.trackChanged(__reverse);
		this.__reverse = false;
	}

	function updateProgress() {
		this.activePlayer.position;
	}

	property bool isPlaying: this.activePlayer && this.activePlayer.isPlaying
	property bool canTogglePlaying: this.activePlayer?.canTogglePlaying ?? false
	function togglePlaying() {
		if (this.canTogglePlaying)
			this.activePlayer.togglePlaying();
	}

	property bool canGoPrevious: this.activePlayer?.canGoPrevious ?? false
	function previous() {
		if (this.canGoPrevious) {
			this.__reverse = true;
			this.activePlayer.previous();
		}
	}

	property bool canGoNext: this.activePlayer?.canGoNext ?? false
	function next() {
		if (this.canGoNext) {
			this.__reverse = false;
			this.activePlayer.next();
		}
	}

	property bool canChangeVolume: this.activePlayer && this.activePlayer.volumeSupported && this.activePlayer.canControl

	property bool loopSupported: this.activePlayer && this.activePlayer.loopSupported && this.activePlayer.canControl
	property var loopState: this.activePlayer?.loopState ?? MprisLoopState.None
	function setLoopState(loopState: var) {
		if (this.loopSupported) {
			this.activePlayer.loopState = loopState;
		}
	}

	property bool shuffleSupported: this.activePlayer && this.activePlayer.shuffleSupported && this.activePlayer.canControl
	property bool hasShuffle: this.activePlayer?.shuffle ?? false
	function setShuffle(shuffle: bool) {
		if (this.shuffleSupported) {
			this.activePlayer.shuffle = shuffle;
		}
	}

	function setActivePlayer(player: MprisPlayer) {
		const targetPlayer = player ?? Mpris.players[0];
		console.log(`[Mpris] Active player ${targetPlayer} << ${activePlayer}`);

		if (targetPlayer && this.activePlayer) {
			this.__reverse = Mpris.players.indexOf(targetPlayer) < Mpris.players.indexOf(this.activePlayer);
		} else {
			// always animate forward if going to null
			this.__reverse = false;
		}

		this.trackedPlayer = targetPlayer;
		root.setPreferredPlayer(targetPlayer);
	}
}
