import QtQuick
import QtQuick.Controls as Controls
import QtQuick.Layouts
import PSHIDBridge

// One whole split into its parts (a tall segmented bar): each part its own
// block with its value inside, a 2 px gap between blocks, the names in the
// legend below, everything on hover.
// parts: [{name, value}] (values in µs; shown from 1 ms on in ms).
// A block is as wide as its share, but at least as wide as its value: a
// small part (the board's 40 µs next to a 1 ms whole) would otherwise be a
// block without a number. The other blocks share the rest by their values.
// Only where not even the values fit side by side are all blocks as wide as
// their shares, the values in those too narrow left out.
ColumnLayout {
    id: bar
    property var parts: []
    readonly property real total: parts.reduce((a, p) => a + Math.max(0, p.value), 0)
    spacing: 10

    FontMetrics {
        id: valueFont
        font.pointSize: Style.fontSize * 0.9
        font.weight: Font.DemiBold
    }

    // Width (px) a part's value needs inside its block, 0 without a block.
    function needed(part) {
        return part.value > 0 ? Math.ceil(valueFont.advanceWidth(Style.us(part.value))) + 16 : 0;
    }

    // The block widths for the room the blocks have (without the gaps).
    function widths(room) {
        const values = bar.parts.map(p => Math.max(0, p.value));
        const need = bar.parts.map(bar.needed);
        const atLeast = values.map(() => false);
        // A part too narrow for its value gets the width of its value; that
        // makes the others narrower, so until none is too narrow any more.
        for (;;) {
            const rest = room - need.reduce((a, w, i) => a + (atLeast[i] ? w : 0), 0);
            const restTotal = values.reduce((a, v, i) => a + (atLeast[i] ? 0 : v), 0);
            const share = i => restTotal > 0 ? values[i] / restTotal * rest : 0;
            const tooNarrow = values.map((v, i) => !atLeast[i] && v > 0 && share(i) < need[i]);
            if (rest < 0)
                return values.map(v => bar.total > 0 ? v / bar.total * room : 0);
            if (!tooNarrow.includes(true))
                return values.map((v, i) => atLeast[i] ? need[i] : share(i));
            tooNarrow.forEach((t, i) => atLeast[i] = atLeast[i] || t);
        }
    }

    Item {
        id: track
        Layout.fillWidth: true
        implicitHeight: 28
        readonly property int gaps: Math.max(0, bar.parts.filter(p => p.value > 0).length - 1) * 2
        // valueFont.height: again when the font changes.
        readonly property var blockWidths: valueFont.height > 0 ? bar.widths(Math.max(0, width - gaps)) : []

        Row {
            anchors.fill: parent
            spacing: 2
            Repeater {
                model: bar.parts
                delegate: Rectangle {
                    id: block
                    required property var modelData
                    required property int index
                    readonly property real share: bar.total > 0 ? Math.max(0, modelData.value) / bar.total : 0
                    width: track.blockWidths[index] ?? 0
                    visible: modelData.value > 0
                    height: track.height
                    radius: 4
                    // A fixed colour per part if given (a part keeps it when
                    // another one is missing), else by position.
                    readonly property int series: modelData.series ?? index
                    color: Style.series[series % Style.series.length]

                    Controls.Label {
                        anchors.left: parent.left
                        anchors.leftMargin: 8
                        anchors.verticalCenter: parent.verticalCenter
                        visible: bar.needed(block.modelData) <= block.width + 0.5
                        text: Style.us(block.modelData.value)
                        font: valueFont.font
                        color: Style.onSeries(block.series)
                    }
                    MouseArea {
                        id: hover
                        anchors.fill: parent
                        anchors.margins: -4
                        hoverEnabled: true
                    }
                    Controls.ToolTip.visible: hover.containsMouse
                    Controls.ToolTip.text: `${block.modelData.name}: ${Style.us(block.modelData.value)} (${Math.round(block.share * 100)} %)`
                    Accessible.name: Controls.ToolTip.text
                }
            }
        }
    }

    // The legend: only the parts that have a block above.
    Flow {
        Layout.fillWidth: true
        spacing: 4
        Repeater {
            model: bar.parts
            delegate: Row {
                required property var modelData
                required property int index
                visible: modelData.value > 0
                spacing: 6
                rightPadding: 12
                Rectangle {
                    anchors.verticalCenter: parent.verticalCenter
                    width: 10
                    height: 10
                    radius: 2
                    color: Style.series[(modelData.series ?? index) % Style.series.length]
                }
                Controls.Label {
                    text: modelData.name
                    color: Style.muted
                }
            }
        }
    }
}
