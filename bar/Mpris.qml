import QtQuick
import QtQuick.Layouts
import QtQuick.Controls
import QtQuick.Effects
import Qt5Compat.GraphicalEffects
import Quickshell
import Quickshell.Widgets
import Quickshell.Services.Mpris
import qs.services as Services

import qs.config
import qs.components
import "../utils/string_utils.js" as StringUtils

Item {
	id: root
	readonly property MprisPlayer activePlayer: Services.Mpris.activePlayer
	readonly property string cleanedTitle: StringUtils.cleanMusicTitle(activePlayer?.trackTitle)

	implicitWidth: activePlayer ? rect.width - General.rectMargin / 1.2 : 0
	height: Bar.height + General.rectMargin / 1.5
	opacity: activePlayer ? 1 : 0

	property real discRotation: 0

	onActivePlayerChanged: discSpinAnim.stop()

	Connections {
		target: Services.Mpris
		function onScratched(direction, speed) {
			const turns = speed >= 1.8 ? 2 : 1;
			discSpinAnim.duration = Math.round(Math.max(220, 520 - speed * 110));
			discSpinAnim.from = root.discRotation;
			discSpinAnim.to = (discSpinAnim.running ? discSpinAnim.to : root.discRotation) + (direction > 0 ? 360 : -360) * turns;
			discSpinAnim.restart();
		}
	}

	NumberAnimation {
		id: discSpinAnim
		target: root
		property: "discRotation"
		duration: 460
		easing.type: Easing.OutQuad
	}

	IRect {
		id: rect
		anchors.verticalCenter: parent.verticalCenter
		implicitWidth: (layout.width + General.rectMargin * 4) * (mouseArea.containsMouse ? Bar.hoverScale : 1.0)
		height: parent.height - General.rectMargin
		radius: Style.rounding.smaller
		color: "transparent"

		// FIXME: at the start, the progress bar's radius will make it go out of bounds. use OpacityMask or something
		Slider {
			id: pBar
			anchors.fill: parent

			handle: Item
			from: 0
			to: activePlayer?.length || 0
			value: Services.Mpris.isScratchingActivePlayer ? Services.Mpris.scratchPos : (activePlayer?.position || 0)
			background: IRect {
				anchors.fill: parent
				color: Colors.accent
				radius: Style.rounding.smaller
			}
			contentItem: Item {
				IRect {
					width: pBar.visualPosition * parent.width
					height: parent.height
					color: Qt.rgba(Colors.accentAlt.r, Colors.accentAlt.g, Colors.accentAlt.b, General.accentTransparency * 1.5)
					radius: Style.rounding.smaller

					Behavior on width {
						NumberAnimation {
							duration: Services.Mpris.isScratchingActivePlayer ? 120 : General.animationDuration / 2
							easing.type: Easing.OutQuad
						}
					}
				}
			}

			// onMoved: {
			//     if (Math.round(root.activePlayer.position) !== Math.round(value)) {
			//         root.activePlayer.position = value;
			//     }
			// }

			// cannot remove and replace with modern non stealing handlers cuz otherwise slider will steal from us
			MouseArea {
				id: mouseArea
				anchors.fill: parent
				acceptedButtons: Qt.MiddleButton | Qt.RightButton | Qt.LeftButton
				cursorShape: Qt.PointingHandCursor
				hoverEnabled: true
				onClicked: mouse => {
					if (mouse.button === Qt.MiddleButton)
						root.activePlayer?.togglePlaying();
					else if (mouse.button === Qt.RightButton)
						Services.Mpris.scratchNext();
				}
				onWheel: mouse => {
					const delta = -mouse.angleDelta.y * Bar.mediaScrollScale;
					if (delta === 0)
						return;
					Services.Mpris.scratchSeek(delta, 0);
				}
			}
		}

		RowLayout {
			id: layout

			x: (parent.width - width) / 2
			y: (parent.height - height) / 2
			spacing: Bar.resourceIconTextSpacing / 1.5

			Behavior on x {
				ISpringAnimation {
					spring: General.springAnimationSpring * 2
					damping: General.springAnimationDamping * 1.3
				}
			}

			Item {
				Layout.preferredWidth: childrenRect.width
				Layout.preferredHeight: childrenRect.height
				width: General.appIconSize
				height: General.appIconSize

				opacity: activePlayer?.playbackState === MprisPlaybackState.Playing ? 1 : Bar.mediaPausedOpacity

				DropShadow {
					anchors.fill: image
					source: image
					opacity: activePlayer?.playbackState === MprisPlaybackState.Playing ? 1 : Bar.mediaPausedOpacity
					radius: 6
					color: Colors.background3

					Behavior on opacity {
						NumberAnimation {
							duration: General.animationDuration / 4
							easing.type: Easing.InOutQuad
						}
					}
				}

				ClippingWrapperRectangle {
					id: image
					anchors.fill: parent
					radius: Services.Mpris.isScratchingActivePlayer ? image.width / 2 : 6
					color: "transparent"

					Behavior on radius {
						NumberAnimation {
							duration: 150
							easing.type: Easing.InOutQuad
						}
					}

					child: Image {
						id: albumArt
						// IconImage makes it less crisp and blurry
						anchors.fill: parent
						rotation: root.discRotation
						source: activePlayer?.trackArtUrl || Quickshell.iconPath(Services.AppSearch.guessIcon(activePlayer?.desktopEntry), "image-missing")
						antialiasing: true
						asynchronous: true
						ColorOverlay {
							property color rawColor: activePlayer?.playbackState === MprisPlaybackState.Playing ? Colors.background1 : Colors.background2
							anchors.fill: albumArt
							source: albumArt
							color: Qt.rgba(rawColor.r, rawColor.g, rawColor.b, General.accentTransparency)

							Behavior on color {
								ColorAnimation {
									duration: General.animationDuration / 4
									easing.type: Easing.InOutQuad
								}
							}
						}
					}
				}

				Behavior on opacity {
					NumberAnimation {
						duration: General.animationDuration / 4
						easing.type: Easing.InOutQuad
					}
				}
			}
			IText {
				animate: true
				color: activePlayer?.playbackState === MprisPlaybackState.Playing ? Qt.rgba(Colors.foreground1.r, Colors.foreground1.g, Colors.foreground1.b, Colors.foreground1.a) : Qt.rgba(Colors.foreground2.r, Colors.foreground2.g, Colors.foreground2.b, Bar.mediaPausedOpacity)
				text: root.cleanedTitle

				Behavior on opacity {
					NumberAnimation {
						duration: General.animationDuration / 4
						easing.type: Easing.InOutQuad
					}
				}

				Behavior on color {
					ColorAnimation {
						duration: General.animationDuration / 4
						easing.type: Easing.InOutQuad
					}
				}
			}
		}
	}

	Behavior on opacity {
		NumberAnimation {
			duration: General.animationDuration / 4
		}
	}

	Behavior on width {
		ISpringAnimation {
			spring: General.springAnimationSpring * 2
			damping: General.springAnimationDamping * 1.3
		}
	}

	Behavior on implicitWidth {
		ISpringAnimation {
			spring: General.springAnimationSpring * 2
			damping: General.springAnimationDamping * 1.3
		}
	}
}
