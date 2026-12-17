#!/usr/bin/env python3
"""Throwaway Qt (PyQt6 or PyQt5) test window for tests/linux_desktop.rs.

Records button clicks, checkbox toggles, text edits, combo selections, menu
activations, and canvas strokes to --log so deskcrew is verified on Qt widgets
as well as GTK 3.
"""
import argparse
import os
import sys

try:
    from PyQt6.QtCore import Qt, QTimer
    from PyQt6.QtGui import QAction, QColor, QFont, QPainter, QPen
    from PyQt6.QtWidgets import (
        QApplication,
        QCheckBox,
        QComboBox,
        QHBoxLayout,
        QLabel,
        QLineEdit,
        QMainWindow,
        QMenu,
        QPushButton,
        QTableWidget,
        QTableWidgetItem,
        QVBoxLayout,
        QWidget,
    )

    LEFT_BTN = Qt.MouseButton.LeftButton
    RIGHT_BTN = Qt.MouseButton.RightButton
    MID_BTN = Qt.MouseButton.MiddleButton
    SHIFT_MOD = Qt.KeyboardModifier.ShiftModifier
    CTRL_MOD = Qt.KeyboardModifier.ControlModifier
    ALT_MOD = Qt.KeyboardModifier.AltModifier
    QT_VER = 6
except ImportError:
    from PyQt5.QtCore import Qt, QTimer
    from PyQt5.QtGui import QColor, QFont, QPainter, QPen
    from PyQt5.QtWidgets import (
        QAction,
        QApplication,
        QCheckBox,
        QComboBox,
        QHBoxLayout,
        QLabel,
        QLineEdit,
        QMainWindow,
        QMenu,
        QPushButton,
        QTableWidget,
        QTableWidgetItem,
        QVBoxLayout,
        QWidget,
    )

    LEFT_BTN = Qt.LeftButton
    RIGHT_BTN = Qt.RightButton
    MID_BTN = Qt.MiddleButton
    SHIFT_MOD = Qt.ShiftModifier
    CTRL_MOD = Qt.ControlModifier
    ALT_MOD = Qt.AltModifier
    QT_VER = 5


def parse_args():
    parser = argparse.ArgumentParser()
    parser.add_argument("--title", required=True)
    parser.add_argument("--log", required=True)
    parser.add_argument("--x", type=int, default=160)
    parser.add_argument("--y", type=int, default=100)
    parser.add_argument("--width", type=int, default=560)
    parser.add_argument("--height", type=int, default=440)
    parser.add_argument("--ocr-banner", default="")
    return parser.parse_args()


def button_name(btn):
    if btn == LEFT_BTN:
        return "Left"
    if btn == MID_BTN:
        return "Middle"
    if btn == RIGHT_BTN:
        return "Right"
    return "Other"


def mods_text(mods):
    names = []
    if mods & SHIFT_MOD:
        names.append("Shift")
    if mods & CTRL_MOD:
        names.append("Control")
    if mods & ALT_MOD:
        names.append("Alt")
    return ",".join(names) if names else "None"


def event_pos(event):
    if QT_VER == 6:
        pt = event.position()
        return int(pt.x()), int(pt.y())
    pt = event.pos()
    return int(pt.x()), int(pt.y())


class PadWidget(QWidget):
    def __init__(self, note, ocr_banner=""):
        super().__init__()
        self._note = note
        self._ocr_banner = ocr_banner
        self._strokes = []
        self._active = None
        self._moves = 0
        self.setAccessibleName("Pad")
        self.setMinimumSize(520, 210)
        self.setMouseTracking(True)

    def paintEvent(self, _event):
        painter = QPainter(self)
        painter.fillRect(self.rect(), QColor(250, 240, 0))
        if self._ocr_banner:
            painter.setPen(QColor(0, 0, 0))
            font = QFont("Sans", 22)
            font.setBold(True)
            painter.setFont(font)
            painter.drawText(20, 44, self._ocr_banner)
        pen = QPen(QColor(16, 32, 144), 4)
        painter.setPen(pen)
        for pts in self._strokes:
            for idx in range(1, len(pts)):
                painter.drawLine(pts[idx - 1][0], pts[idx - 1][1], pts[idx][0], pts[idx][1])
        painter.end()

    def mousePressEvent(self, event):
        x, y = event_pos(event)
        self._moves = 0
        pts = [(x, y)]
        self._strokes.append(pts)
        self._active = pts
        self._note(f"down {button_name(event.button())} {x},{y} mods={mods_text(event.modifiers())}")
        self.update()

    def mouseDoubleClickEvent(self, event):
        x, y = event_pos(event)
        self._note(f"double {x},{y}")

    def mouseMoveEvent(self, event):
        if self._active is not None and event.buttons():
            x, y = event_pos(event)
            self._moves += 1
            self._active.append((x, y))
            self.update()

    def mouseReleaseEvent(self, event):
        x, y = event_pos(event)
        self._note(f"up {button_name(event.button())} {x},{y} moves={self._moves}")
        self._active = None
        self.update()
        if event.button() == RIGHT_BTN:
            menu = QMenu(self)
            popped = QAction("Popped", menu)
            popped.triggered.connect(lambda: self._note("popped"))
            menu.addAction(popped)
            menu.popup(self.mapToGlobal(event.pos() if QT_VER == 5 else event.position().toPoint()))


def main():
    args = parse_args()

    def note(line):
        with open(args.log, "a", encoding="utf-8") as fh:
            fh.write(f"{line}\n")
            fh.flush()

    app = QApplication([sys.argv[0]])
    win = QMainWindow()
    win.setWindowTitle(args.title)
    win.resize(args.width, args.height)
    if os.environ.get("DISPLAY"):
        win.move(args.x, args.y)

    # Menu bar: File -> Save, Unavailable (disabled)
    file_menu = win.menuBar().addMenu("File")
    save_act = QAction("Save", win)
    unavail_act = QAction("Unavailable", win)
    unavail_act.setEnabled(False)
    file_menu.addAction(save_act)
    file_menu.addAction(unavail_act)

    central = QWidget()
    layout = QVBoxLayout(central)
    win.setCentralWidget(central)

    status = QLabel("Ready")
    layout.addWidget(status)
    save_act.triggered.connect(lambda: (status.setText("Menu Save"), note("menu Save")))

    btn_row = QHBoxLayout()
    alpha = QPushButton("Alpha")
    alpha.clicked.connect(lambda: (status.setText("Pressed Alpha"), note("click Alpha")))
    btn_row.addWidget(alpha)

    beta = QPushButton("Beta")
    beta.clicked.connect(lambda: (status.setText("Pressed Beta"), note("click Beta")))
    btn_row.addWidget(beta)

    locked = QPushButton("Locked")
    locked.setEnabled(False)
    btn_row.addWidget(locked)
    layout.addLayout(btn_row)

    ctrl_row = QHBoxLayout()
    wrap = QCheckBox("Wrap")
    wrap.toggled.connect(lambda checked: note(f"wrap {bool(checked)}"))
    ctrl_row.addWidget(wrap)

    field = QLineEdit("start")
    field.setAccessibleName("Field")
    field.textChanged.connect(lambda text: note(f"field {text}"))
    # What a real edit ends with: Qt sends this when the box loses focus or Enter is pressed.
    field.editingFinished.connect(lambda: note(f"finished {field.text()}"))
    ctrl_row.addWidget(field)

    colour = QComboBox()
    colour.setAccessibleName("Colour")
    colour.addItems(["Red", "Green", "Blue"])
    colour.currentTextChanged.connect(lambda text: note(f"colour {text}"))
    ctrl_row.addWidget(colour)
    layout.addLayout(ctrl_row)

    table = QTableWidget(3, 2)
    table.setAccessibleName("Stock")
    table.setHorizontalHeaderLabels(["Fruit", "Count"])
    table.setMaximumHeight(95)
    for row_idx, (fruit, count) in enumerate((("Apples", "12"), ("Pears", "7"), ("Plums", "30"))):
        table.setItem(row_idx, 0, QTableWidgetItem(fruit))
        table.setItem(row_idx, 1, QTableWidgetItem(count))
    layout.addWidget(table)

    pad = PadWidget(note, args.ocr_banner)
    layout.addWidget(pad, 1)

    win.show()
    QTimer.singleShot(80, lambda: note("ready"))
    return app.exec() if QT_VER == 6 else app.exec_()


if __name__ == "__main__":
    sys.exit(main())
