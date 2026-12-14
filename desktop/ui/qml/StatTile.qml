import QtQuick
import QtQuick.Controls as Controls
import QtQuick.Layouts
import PSHIDBridge

// A tile with an icon, a label (and a "?" next to it if `help` is set), a
// big value (with `aside` a second, smaller one next to it, coloured by
// `asideLevel`) and a line below.
Rectangle {
    id: tile

    property string icon
    property string label
    property string value
    property string detail
    property string aside: ""
    property string asideLevel: ""
    property string level: ""
    property string help: ""
    default property alias extra: extraColumn.data

    Layout.fillWidth: true
    Layout.fillHeight: true
    implicitHeight: col.implicitHeight + 2 * Style.pad
    color: Style.surface
    radius: Style.radius
    border.color: Style.border

    ColumnLayout {
        id: col
        anchors.fill: parent
        anchors.margins: Style.pad
        spacing: 4

        RowLayout {
            spacing: 8
            Rectangle {
                implicitWidth: 30
                implicitHeight: 30
                radius: 8
                color: Style.tint(Style.stateColor(tile.level === "" ? "accent" : tile.level), 0.15)
                AppIcon {
                    anchors.centerIn: parent
                    name: tile.icon
                    color: Style.stateColor(tile.level === "" ? "accent" : tile.level)
                    implicitWidth: 18
                    implicitHeight: 18
                }
            }
            Controls.Label {
                Layout.fillWidth: tile.help === ""
                // With a "?": right after the text (rounded up: the layout
                // rounds widths down, which would cut the text off).
                Layout.maximumWidth: tile.help === "" ? -1 : Math.ceil(implicitWidth) + 1
                text: tile.label
                color: Style.muted
                font.weight: Font.DemiBold
                elide: Text.ElideRight
            }
            HelpHint {
                visible: tile.help !== ""
                text: tile.help
            }
            Item {
                visible: tile.help !== ""
                Layout.fillWidth: true
            }
        }
        RowLayout {
            Layout.fillWidth: true
            Layout.topMargin: 4
            spacing: 12
            Controls.Label {
                Layout.fillWidth: tile.aside === ""
                Layout.alignment: Qt.AlignBaseline
                text: tile.value
                color: tile.level === "bad" || tile.level === "warn" ? Style.stateColor(tile.level) : Style.text
                font.pointSize: Style.fontSize * 1.45
                font.weight: Font.DemiBold
                elide: Text.ElideRight
            }
            Controls.Label {
                visible: tile.aside !== ""
                Layout.fillWidth: true
                Layout.alignment: Qt.AlignBaseline
                text: tile.aside
                color: tile.asideLevel === "" ? Style.muted : Style.stateColor(tile.asideLevel)
                font.pointSize: Style.fontSize * 1.1
                font.weight: Font.DemiBold
                elide: Text.ElideRight
            }
        }
        Controls.Label {
            Layout.fillWidth: true
            visible: tile.detail !== ""
            text: tile.detail
            color: Style.muted
            wrapMode: Text.WordWrap
        }
        ColumnLayout {
            id: extraColumn
            Layout.fillWidth: true
            spacing: 4
        }
        Item { Layout.fillHeight: true }
    }
}
