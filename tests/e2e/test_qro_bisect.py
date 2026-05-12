"""Track B bisect — does the QRO RPC hang on ubuntu-latest reproduce
with a plugin that does NOT emit Qt signals from inside init_callback?

If `test_basic_module_cpp.returnTrue()` ALSO hangs in this same CI
environment, the bug is in the pure QRO transport layer
(cpp/implementations/qt_remote/remote_transport.cpp). If it passes
cleanly within a few seconds, the bug is specific to chat_module's
re-entrant emit pattern from synchronous dispatch.

Single-daemon, no nwaku, no two-container handshake — minimum noise.
A returnTrue is a zero-arg synchronous method that returns `true`
immediately; same QVariant return shape as initChat's reply path.
"""
from __future__ import annotations

import os
import uuid
from pathlib import Path

import pytest

from logoscore import LogoscoreDockerDaemon, docker_available, image_present

MODULE = "test_basic_module_cpp"
METHOD = "returnTrue"
HARD_TIMEOUT_S = 8.0  # well under the SDK's 20s waitForFinished default;
                     # if returnTrue takes anywhere near 20s, we're hung.


@pytest.fixture(scope="module")
def _track_b_env_or_skip() -> tuple[str, Path]:
    image = os.environ.get("LOGOSCORE_IMAGE", "logoscore:smoke-portable")
    modules_dir_env = os.environ.get("LOGOSCORE_TEST_MODULES_DIR")
    if not docker_available():
        pytest.skip("docker not available on host")
    if not image_present(image):
        pytest.skip(f"logoscore image {image!r} not present")
    if not modules_dir_env:
        pytest.skip("LOGOSCORE_TEST_MODULES_DIR not set")
    modules_dir = Path(modules_dir_env)
    if not modules_dir.is_dir():
        pytest.skip(f"LOGOSCORE_TEST_MODULES_DIR={modules_dir} is not a directory")
    return image, modules_dir


def test_returntrue_does_not_hang(_track_b_env_or_skip: tuple[str, Path]) -> None:
    """A trivial bisect — load test_basic_module_cpp, call returnTrue,
    require it to complete within HARD_TIMEOUT_S.

    On a non-hanging build this passes in <2s (load+call combined).
    On a hung QRO reply path it hits the timeout-then-exit-4 path
    described in daemon-rpc-investigation-handoff.md.
    """
    image, modules_dir = _track_b_env_or_skip

    container_name = f"logoscore-bisect-{uuid.uuid4().hex[:8]}"
    with LogoscoreDockerDaemon(
        image=image,
        modules_dir=modules_dir,
        container_name=container_name,
        startup_timeout=60.0,
        # Match chat-module e2e's flags so the env is identical to the
        # one that triggers the hang there.
        extra_args=["--verbose"],
    ) as daemon:
        client = daemon.client()

        # LogoscoreClient.load_module() uses client's default timeout (30s)
        # — no per-call timeout kwarg. The bisect signal is on `call()`
        # below; load_module is just setup.
        load_result = client.load_module(MODULE)
        # Daemon returns status='ok' (not 'success') from load-module.
        assert load_result.get("status") == "ok", (
            f"load_module({MODULE}) failed: {load_result!r}"
        )

        # The actual bisect signal. If this raises MethodError or times
        # out, the hang reproduces without chat_module's re-entrant emit.
        result = client.call(MODULE, METHOD, timeout=HARD_TIMEOUT_S)
        assert result is True, (
            f"{MODULE}.{METHOD}() returned {result!r}, expected True"
        )
