"""Check only our own GUI controls, without sending desktop input, capturing the screen or calling a model."""

import ctypes as c
import os
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

user = c.windll.user32
user.GetDlgItem.restype = c.c_void_p
user.FindWindowExW.restype = c.c_void_p
user.SendMessageW.restype = c.c_ssize_t


def wait_for(test):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        value = test()
        if value:
            return value
        time.sleep(0.08)
    raise TimeoutError(test.__code__.co_firstlineno)


def find(pid, name):
    last = None
    while raw := user.FindWindowExW(None, last, name, None):
        last = c.c_void_p(raw)
        owner = c.c_uint()
        user.GetWindowThreadProcessId(last, c.byref(owner))
        if owner.value == pid and user.IsWindowVisible(last):
            return last
    return None


def read(hwnd):
    buf = c.create_unicode_buffer(2048)
    user.SendMessageW(hwnd, 13, len(buf), buf)
    return buf.value


def address():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return f"ws://127.0.0.1:{sock.getsockname()[1]}/v1/session"


def launch(gui, env, model=None):
    with subprocess.Popen([gui, "--lang", "zh-Hans", "--brain", address()], env=env) as proc:
        try:
            main = wait_for(lambda: find(proc.pid, "FreefallLauncher"))

            def control(number):
                handle = user.GetDlgItem(main, number)
                assert handle
                return c.c_void_p(handle)

            def click(number):
                button = control(number)
                assert user.IsWindowEnabled(button) and user.IsWindowVisible(button)
                user.SendMessageW(button, 0xF5, 0, 0)  # BM_CLICK

            def edit():
                click(111)
                wait_for(lambda: user.IsWindowEnabled(control(112)) and user.IsWindowVisible(control(112)))

            assert read(control(104)) == "开始任务"
            if model:
                assert model in read(control(208))
            else:
                assert "本地演示" in read(control(208))
            click(104)
            assert "请先输入" in read(control(106))
            click(110)
            assert read(control(104)) == "Start task"
            click(110)
            assert read(control(104)) == "开始任务"
            edit()
            assert not read(control(112))
            sample = "请用简体中文回答。\r\nPreserve path names."
            user.SendMessageW(control(112), 12, 0, sample)
            click(113)
            wait_for(lambda: user.IsWindowVisible(control(111)))
            assert "已保存" in read(control(106))
            edit()
            assert read(control(112)) == sample
            click(114)
            click(108)
            status = wait_for(lambda: find(proc.pid, "FreefallHudStatus"))
            assert "本地演示" in read(status)
            button = wait_for(lambda: find(proc.pid, "FreefallHudControl"))
            assert read(button) == "打开"
            user.PostMessageW(button, 0x202, 0, 0)  # WM_LBUTTONUP on the demo's own Open button
            wait_for(lambda: user.IsWindowVisible(main))
            assert not user.IsWindowVisible(status)
            # Deny before the first frame in this isolated profile.
            user.SendMessageW(control(101), 12, 0, "测试共享提示")
            click(104)
            wait_for(lambda: user.IsWindowVisible(main) and read(control(107)) == "拒绝")
            question = read(control(106))
            assert "整个主屏幕" in question and "接收方" in question and "自定义指令" in question
            if model:
                assert model in question, question
            click(107)
            wait_for(lambda: read(button) == "打开")
            user.PostMessageW(button, 0x202, 0, 0)
            wait_for(lambda: user.IsWindowVisible(main))
            assert "no screen sent" in read(control(106)) or "未发送屏幕" in read(control(106))
            user.PostMessageW(main, 0x10, 0, 0)
            assert proc.wait(timeout=10) == 0
        finally:
            if proc.poll() is None:
                proc.terminate()


if __name__ == "__main__":
    folder = Path(sys.argv[1]).resolve()
    gui = folder / "Freefall.exe"
    with tempfile.TemporaryDirectory() as tmp:
        env = dict(
            os.environ,
            APPDATA=tmp,
            USERPROFILE=tmp,
            FREEFALL_DATA_DIR=tmp,
            FREEFALL_PROVIDER="fake:demo",
            FREEFALL_DECIDER="local",
            FREEFALL_STT="off",
        )
        subprocess.run([gui, "--self-test"], env=env, check=True, timeout=20)
        print("HUD self-test passed", flush=True)
        launch(gui, env)
        print("Language, validation, isolated instructions, demo, return and consent denial passed", flush=True)
        assert not (Path(tmp) / ".freefall" / "client-consent.json").exists()
        assert (Path(tmp) / "Freefall" / "ui-language.txt").read_text() == "zh-Hans"
        assert (Path(tmp) / "instructions.json").is_file()
    model_file = gui.with_suffix(".model.txt")
    if model_file.exists():
        model = model_file.read_text(encoding="utf-8-sig").strip()
        assert model
        with tempfile.TemporaryDirectory() as tmp:
            env.update(APPDATA=tmp, USERPROFILE=tmp, HOME=tmp, FREEFALL_DATA_DIR=tmp)
            env.pop("FREEFALL_PROVIDER")
            # No external gateway, even if a consent regression lets a request through.
            env["FREEFALL_OPENAI_COMPATIBLE_BASE_URL"] = "http://127.0.0.1:1/v1"
            launch(gui, env, model)
            assert not (Path(tmp) / ".freefall" / "client-consent.json").exists()
            print(f"Portable model shown in launcher and session approval, sharing declined: {model}", flush=True)
