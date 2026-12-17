"""
A web client session whose backend fails at once must still tell the browser why. The browser
creates the session, then loads the page and attaches, which can be after the session ended.
"""
import asyncio
import json
from uuid import uuid4

import aiohttp

from .api_client import admin_client, sdk
from .conftest import ProcessManager
from .util import alloc_port, wait_port


class Test:
    def test_a_page_that_attaches_late_gets_the_reason(self, processes: ProcessManager, timeout):
        wg = processes.start_wg()
        wait_port(wg.http_port, for_process=wg.process, recv=False)
        url = f"https://localhost:{wg.http_port}"

        with admin_client(url) as api:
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
                            interactive_logon=False,
                            verify_tls=False,
                            host="localhost",
                            port=alloc_port(),  # nothing listens: the connection fails at once
                            username="user",
                            auth=sdk.RdpTargetAuth(
                                sdk.RdpTargetAuthRdpTargetPasswordAuth(kind="Password", password="123")
                            ),
                        )
                    ),
                )
            )
            api.add_target_role(target.id, role.id)

        async def attach_late():
            headers = {"Host": f"localhost:{wg.http_port}"}
            async with aiohttp.ClientSession() as session:
                await session.post(
                    f"{url}/@warpgate/api/auth/login",
                    json={"username": user.username, "password": "123"},
                    headers=headers,
                    ssl=False,
                )
                created = await session.post(
                    f"{url}/@warpgate/api/web-desktop/sessions",
                    json={"target_id": str(target.id)},
                    headers=headers,
                    ssl=False,
                )
                session_id = (await created.json())["session_id"]
                await asyncio.sleep(2)  # the page loads; the backend has failed by now

                found = await session.get(
                    f"{url}/@warpgate/api/web-desktop/sessions/{session_id}", headers=headers, ssl=False
                )
                assert found.status == 200, f"the ended session is gone: {found.status}"

                ws = await session.ws_connect(
                    url.replace("https:", "wss:") + f"/@warpgate/api/web-desktop/sessions/{session_id}/stream",
                    ssl=False,
                )
                messages = [json.loads(msg.data) async for msg in ws if msg.type == aiohttp.WSMsgType.TEXT]
                return messages

        messages = asyncio.run(asyncio.wait_for(attach_late(), timeout=30))
        closed = [m for m in messages if m.get("phase") == "closed"]
        assert closed, f"no closed phase: {messages}"
        assert closed[-1].get("reason") == "error" and closed[-1].get("message"), closed[-1]
