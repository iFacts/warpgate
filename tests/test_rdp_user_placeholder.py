"""
One RDP target for every user: `{user}` in the target's username and in its password's secret
reference field is filled with the connecting Warpgate user's name, up to any `@`.

The e2e xrdp image has a single account (`user`, password `123`) and accepts a second connection
whatever the password (see test_secret_backend_vault.py), so these tests assert what Warpgate
does with the name: which Vault field it reads, and that it refuses rather than falls back.
"""
import asyncio
import json
import time
from uuid import uuid4

import aiohttp

from .api_client import admin_client, sdk
from .conftest import ProcessManager, VaultInstance
from .test_secret_backend_vault import FRAME_TIMEOUT, _start_wg_with_backends, _vault_backend
from .util import wait_port


async def _open_desktop(url, port, username, target_id):
    """(got a frame, closed with an error, messages) for one web-desktop session"""
    headers = {"Host": f"localhost:{port}"}
    async with aiohttp.ClientSession() as session:
        login = await session.post(
            f"{url}/@warpgate/api/auth/login",
            json={"username": username, "password": "123"},
            headers=headers,
            ssl=False,
        )
        assert login.status // 100 == 2, f"login failed: {login.status}"
        created = await session.post(
            f"{url}/@warpgate/api/web-desktop/sessions",
            json={"target_id": str(target_id)},
            headers=headers,
            ssl=False,
        )
        assert created.status == 201, f"session create failed: {created.status} {await created.text()}"
        session_id = (await created.json())["session_id"]
        ws = await session.ws_connect(
            url.replace("https:", "wss:") + f"/@warpgate/api/web-desktop/sessions/{session_id}/stream",
            ssl=False,
        )
        got_frame = got_error = False
        messages = []
        deadline = time.monotonic() + FRAME_TIMEOUT
        while time.monotonic() < deadline and not (got_frame or got_error):
            try:
                msg = await ws.receive(timeout=deadline - time.monotonic())
            except asyncio.TimeoutError:
                break
            if msg.type == aiohttp.WSMsgType.BINARY:
                got_frame = True
            elif msg.type == aiohttp.WSMsgType.TEXT:
                parsed = json.loads(msg.data)
                messages.append({k: v for k, v in parsed.items() if k != "data"})
                got_frame |= parsed.get("type") == "resize"
                got_error |= parsed.get("phase") == "closed"
            else:
                break
        await session.delete(
            f"{url}/@warpgate/api/web-desktop/sessions/{session_id}", headers=headers, ssl=False
        )
        return got_frame, got_error, messages


class TestRdpUserPlaceholder:
    def test_each_user_logs_on_with_their_own_account(self, processes: ProcessManager, timeout):
        rdp_port = processes.start_rdp_server()
        wait_port(rdp_port, recv=False)
        time.sleep(3)  # xrdp accepts TCP before sesman can start a session

        vault: VaultInstance = processes.start_vault()
        # Only the xrdp account `user` has a password: nobody else may log on.
        vault.kv_put("secret", "rdp", user="123")

        wg = _start_wg_with_backends(
            processes, [_vault_backend("vault-test", vault.addr, token=vault.root_token)]
        )
        url = f"https://localhost:{wg.http_port}"

        with admin_client(url) as api:
            role = api.create_role(sdk.RoleDataRequest(name=f"role-{uuid4()}"))
            users = {}
            for name in ["user@example.com", "nobody@example.com", "bad user"]:
                users[name] = api.create_user(sdk.CreateUserRequest(username=name))
                api.create_password_credential(users[name].id, sdk.NewPasswordCredential(password="123"))
                api.add_user_role(users[name].id, role.id)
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
                            interactive_logon=False,
                            host="localhost",
                            port=rdp_port,
                            username="{user}",
                            auth=sdk.RdpTargetAuth(
                                sdk.RdpTargetAuthRdpTargetPasswordAuth(
                                    kind="Password",
                                    password="secret://vault-test/secret/rdp#{user}",
                                )
                            ),
                            verify_tls=False,
                        )
                    ),
                )
            )
            api.add_target_role(target.id, role.id)
            # The stored target keeps the placeholder; it is filled per connection.
            stored = api.get_target(target.id).options.actual_instance
            assert stored.username == "{user}"

        def run(username):
            loop = asyncio.new_event_loop()
            try:
                return loop.run_until_complete(_open_desktop(url, wg.http_port, username, target.id))
            finally:
                loop.close()

        got_frame, got_error, messages = run("user@example.com")
        assert got_frame and not got_error, f"user@example.com should log on as `user`: {messages}"

        got_frame, got_error, messages = run("nobody@example.com")
        assert got_error and not got_frame, f"no Vault field for `nobody`, so no session: {messages}"

        got_frame, got_error, messages = run("bad user")
        assert got_error and not got_frame, f"`bad user` must be refused: {messages}"
        assert "cannot be used to log on" in json.dumps(messages), messages
