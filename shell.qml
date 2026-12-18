//@ pragma UseQApplication

import Quickshell
import Quickshell.Io
import "bar"
import "popups/launcher"

import QtQuick

import core

import qs.services

Scope {
	id: root

	property var standaloneObj: ({})

	function parseSeekDelta(delta: string): real {
		const s = delta.trim();
		if (s.endsWith("+"))
			return parseFloat(s.slice(0, -1));
		if (s.endsWith("-"))
			return -parseFloat(s.slice(0, -1));
		return parseFloat(s);
	}

	Bar {}

	PersistentProperties {
		id: loaderProp
		reloadableId: "launcherLoaderProp"

		property bool active: false
	}
	// TODO: cache/don't destory when closed(active=false)
	LazyLoader {
		id: launcherLoader

		active: loaderProp.active

		component: Launcher {
			parentLoader: loaderProp
		}
	}

	IpcHandler {
		target: "qs"

		function reload(hard: bool): void {
			Quickshell.reload(hard);
		}
	}
	IpcHandler {
		target: "launcher"

		function toggle() {
			loaderProp.active = !loaderProp.active;
		}

		function standalone(component: string): void {
			if (root.standaloneObj.name === component) {
				root.standaloneObj.obj.active = !root.standaloneObj.obj.active;
				return;
			}
			root.standaloneObj.obj = Qt.createComponent("popups/launcher/StandaloneLauncher.qml", Component.PreferSynchronous, root).createObject(root, {
				componentName: component
			});
			root.standaloneObj.name = component;
		}
	}

	IpcHandler {
		target: "mpris"

		function seek(delta: string): void {
			const val = root.parseSeekDelta(delta);
			if (!Number.isFinite(val) || val === 0)
				return;
			Mpris.scratchSeek(val, 0, "", false);
		}

		function seekPlayer(delta: string, player: string): void {
			const val = root.parseSeekDelta(delta);
			if (!Number.isFinite(val) || val === 0)
				return;
			Mpris.scratchSeek(val, 0, player, false);
		}

		function forward(seconds: real): void {
			const val = Math.abs(seconds);
			if (!Number.isFinite(val) || val === 0)
				return;
			Mpris.scratchSeek(val, 0, "", false);
		}

		function forwardPlayer(seconds: real, player: string): void {
			const val = Math.abs(seconds);
			if (!Number.isFinite(val) || val === 0)
				return;
			Mpris.scratchSeek(val, 0, player, false);
		}

		function backward(seconds: real): void {
			const val = Math.abs(seconds);
			if (!Number.isFinite(val) || val === 0)
				return;
			Mpris.scratchSeek(-val, 0, "", false);
		}

		function backwardPlayer(seconds: real, player: string): void {
			const val = Math.abs(seconds);
			if (!Number.isFinite(val) || val === 0)
				return;
			Mpris.scratchSeek(-val, 0, player, false);
		}

		function setPosition(position: real): void {
			Mpris.scratchSetPosition(position, "", false);
		}

		function setPositionPlayer(position: real, player: string): void {
			Mpris.scratchSetPosition(position, player, false);
		}
	}

	Connections {
		target: Quickshell
		function onReloadCompleted() {
			Quickshell.inhibitReloadPopup();
		}
		// function onReloadFailed() {
		//     Quickshell.inhibitReloadPopup();
		// }
	}
}
