import asyncio
import json
import time
from uuid import uuid4

import aiohttp
import pytest

from .api_client import admin_client, sdk
from .conftest import ProcessManager, WarpgateProcess
from .util import wait_port

CONNECT_TIMEOUT = 40


def _rdp_user_and_target(api, rdp_port):
    role = api.create_role(sdk.RoleDataRequest(name=f"role-{uuid4()}"))
    user = api.create_user(sdk.CreateUserRequest(username=f"user-{uuid4()}"))
    api.create_password_credential(user.id, sdk.NewPasswordCredential(password="123"))
    api.add_user_role(user.id, role.id)
    target = api.create_target(
        sdk.TargetDataRequest(
            name=f"rdp-{uuid4()}",
            require_approval=False,
            ticket_requests_disabled=False,
            ticket_require_approval=False,
            options=sdk.TargetOptions(
                sdk.TargetOptionsTargetRdpOptions(
                    kind="Rdp",
                    compression=sdk.RdpTargetCompression.REMOTEFX,
                    tls_security=sdk.RdpTlsSecurity.TLS12,
                    host="localhost",
                    port=rdp_port,
                    username="user",
                    auth=sdk.RdpTargetAuth(
                        sdk.RdpTargetAuthRdpTargetPasswordAuth(
                            kind="Password", password="123"
                        )
                    ),
                    verify_tls=False,
                    interactive_logon=False,
                )
            ),
        )
    )
    api.add_target_role(target.id, role.id)
    return user, target


class Client:
    """A logged-in browser with one web desktop session, kept open by its stream."""

    def __init__(self, url):
        self.url = url
        self.http = aiohttp.ClientSession(connector=aiohttp.TCPConnector(ssl=False))
        self.ws = None
        self.session_id = None

    async def login(self, username):
        resp = await self.http.post(
            f"{self.url}/@warpgate/api/auth/login",
            json={"username": username, "password": "123"},
        )
        assert resp.status // 100 == 2, f"login failed: {resp.status}"

    async def open_desktop(self, target):
        created = await self.http.post(
            f"{self.url}/@warpgate/api/web-desktop/sessions",
            json={"target_id": str(target.id)},
        )
        assert created.status == 201, await created.text()
        self.session_id = (await created.json())["session_id"]
        self.ws = await self.http.ws_connect(
            self.url.replace("https:", "wss:")
            + f"/@warpgate/api/web-desktop/sessions/{self.session_id}/stream"
        )
        deadline = time.monotonic() + CONNECT_TIMEOUT
        while time.monotonic() < deadline:
            msg = await self.ws.receive(timeout=deadline - time.monotonic())
            if msg.type != aiohttp.WSMsgType.TEXT:
                continue
            parsed = json.loads(msg.data)
            if parsed.get("type") == "state":
                assert parsed.get("phase") != "closed", f"session closed: {parsed}"
                if parsed.get("phase") == "connected":
                    return
        pytest.fail("the RDP session never connected")

    def files_base(self, session_id=None):
        return f"/@warpgate/api/web-desktop/sessions/{session_id or self.session_id}/files"

    async def request(self, method, path, **kwargs):
        resp = await self.http.request(method, f"{self.url}{path}", **kwargs)
        return resp.status, await resp.read()

    async def close(self):
        if self.session_id:
            await self.http.delete(
                f"{self.url}/@warpgate/api/web-desktop/sessions/{self.session_id}"
            )
        await self.http.close()


class Test:
    @pytest.mark.asyncio
    async def test_no_drive_while_the_parameter_is_off(
        self, processes: ProcessManager, timeout, shared_wg: WarpgateProcess
    ):
        rdp_port = processes.start_rdp_server()
        wait_port(rdp_port, recv=False)
        time.sleep(3)
        url = f"https://localhost:{shared_wg.http_port}"
        with admin_client(url) as api:
            assert not api.get_parameters().web_desktop_drive_enabled
            user, target = _rdp_user_and_target(api, rdp_port)

        client = Client(url)
        try:
            await client.login(user.username)
            await client.open_desktop(target)
            status, _ = await client.request("GET", client.files_base())
            assert status == 404
            status, _ = await client.request(
                "PUT", f"{client.files_base()}/a.txt", data=b"x"
            )
            assert status == 404
        finally:
            await client.close()

    @pytest.mark.asyncio
    async def test_upload_list_download_and_cleanup(
        self, processes: ProcessManager, timeout
    ):
        rdp_port = processes.start_rdp_server()
        wg = processes.start_wg()
        wait_port(wg.http_port, for_process=wg.process, recv=False)
        wait_port(rdp_port, recv=False)
        time.sleep(3)
        url = f"https://localhost:{wg.http_port}"
        with admin_client(url) as api:
            api.update_parameters(sdk.ParameterUpdate(web_desktop_drive_enabled=True))
            user, target = _rdp_user_and_target(api, rdp_port)
            other, _ = _rdp_user_and_target(api, rdp_port)

        drives = wg.config_path.parent / "data" / "web-desktop-drives"
        client = Client(url)
        intruder = Client(url)
        try:
            await client.login(user.username)
            await client.open_desktop(target)
            base = client.files_base()

            assert await client.request("GET", base) == (200, b"[]")

            payload = bytes(range(256)) * 4096  # 1 MiB, above the 64 KiB API body limit
            status, body = await client.request("PUT", f"{base}/setup.msi", data=payload)
            assert status == 201, body
            status, body = await client.request("GET", base)
            assert status == 200
            assert json.loads(body) == [{"name": "setup.msi", "size": len(payload)}]
            assert await client.request("GET", f"{base}/setup.msi") == (200, payload)
            assert (drives / client.session_id / "setup.msi").read_bytes() == payload

            # Names must stay inside the drive.
            status, _ = await client.request("PUT", f"{base}/..%2Fescape", data=b"x")
            assert status == 400
            status, _ = await client.request("GET", f"{base}/missing.txt")
            assert status == 404

            # Another user cannot reach this session's drive.
            await intruder.login(other.username)
            for method, path, data in [
                ("GET", base, None),
                ("GET", f"{base}/setup.msi", None),
                ("PUT", f"{base}/planted.txt", b"x"),
            ]:
                status, _ = await intruder.request(method, path, data=data)
                assert status == 404, (method, path, status)
            assert not (drives / client.session_id / "planted.txt").exists()

            session_dir = drives / client.session_id
            await client.close()
            client.session_id = None
            deadline = time.monotonic() + 15
            while session_dir.exists() and time.monotonic() < deadline:
                await asyncio.sleep(0.3)
            assert not session_dir.exists(), "the drive outlived its session"

            # The transfers are in the session log, which is written asynchronously.
            wanted = {
                "Uploaded a file to the shared drive",
                "Downloaded a file from the shared drive",
            }
            deadline = time.monotonic() + 15
            while True:
                with admin_client(url) as api:
                    logs = api.get_logs(sdk.GetLogsRequest(session_id=session_dir.name))
                messages = {entry.text for entry in logs}
                if wanted <= messages or time.monotonic() > deadline:
                    break
                await asyncio.sleep(0.5)
            assert wanted <= messages, messages
        finally:
            await client.close()
            await intruder.close()

    @pytest.mark.asyncio
    async def test_files_reach_the_node_that_runs_the_session(
        self, processes: ProcessManager, timeout
    ):
        # Two nodes on one database, each with its own data directory: the drive exists
        # only on node A, so node B must forward every file request there.
        rdp_port = processes.start_rdp_server()
        node_a = processes.start_wg()
        wait_port(node_a.http_port, for_process=node_a.process, recv=False)
        node_b = processes.start_wg(share_with=node_a, own_config_dir=True)
        wait_port(node_b.http_port, for_process=node_b.process, recv=False)
        wait_port(rdp_port, recv=False)
        time.sleep(3)
        url_a = f"https://localhost:{node_a.http_port}"
        url_b = f"https://localhost:{node_b.http_port}"
        with admin_client(url_a) as api:
            api.update_parameters(sdk.ParameterUpdate(web_desktop_drive_enabled=True))
            user, target = _rdp_user_and_target(api, rdp_port)

        on_a = Client(url_a)
        on_b = Client(url_b)
        try:
            await on_a.login(user.username)
            await on_a.open_desktop(target)
            await on_b.login(user.username)
            base = on_b.files_base(on_a.session_id)

            payload = b"forwarded " * 200_000  # 2 MB, streamed through node B
            status, body = await on_b.request("PUT", f"{base}/via-b.bin", data=payload)
            assert status == 201, body
            drive_a = node_a.config_path.parent / "data" / "web-desktop-drives"
            assert (drive_a / on_a.session_id / "via-b.bin").read_bytes() == payload
            assert not (node_b.config_path.parent / "data" / "web-desktop-drives").exists()

            status, body = await on_b.request("GET", base)
            assert status == 200
            assert json.loads(body) == [{"name": "via-b.bin", "size": len(payload)}]
            assert await on_b.request("GET", f"{base}/via-b.bin") == (200, payload)
        finally:
            await on_b.close()
            await on_a.close()
