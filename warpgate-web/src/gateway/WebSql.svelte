<script lang="ts">
    import type { SQLNamespace } from '@codemirror/lang-sql'
    import { faDatabase, faPlay, faStop } from '@fortawesome/free-solid-svg-icons'
    import { Button } from '@sveltestrap/sveltestrap'
    import { autosave } from 'common/autosave'
    import { stringifyError } from 'common/errors'
    import { handleReauthError } from 'common/reauth'
    import WebClientStatus from 'common/WebClientStatus.svelte'
    import { onDestroy, onMount } from 'svelte'
    import { get } from 'svelte/store'
    import Fa from 'svelte-fa'
    import { api, ResponseError, type WebClientSessionInfo } from './lib/api'
    import {
        ReconnectingWebSocket,
        SocketState,
    } from './lib/ReconnectingWebSocket.svelte'
    import type { SessionPhase } from './lib/webClientSession'
    import Explorer from './webSql/Explorer.svelte'
    import ResultGrid from './webSql/ResultGrid.svelte'
    import SqlEditor from './webSql/SqlEditor.svelte'
    import {
        type OutputItem,
        type QueryResult,
        mayChangeDatabase,
        quoteName,
        type ResultSet,
        resultSets,
        trackDrag,
    } from './webSql/types'

    interface Props {
        params: { sessionId?: string; targetId?: string }
    }
    let { params }: Props = $props()

    type ServerMessage =
        | ({ type: 'state' } & SessionPhase)
        | ({ type: 'result_set'; query_id: number } & ResultSet)
        | { type: 'message'; query_id: number; text: string; is_error: boolean }
        | {
              type: 'query_done'
              query_id: number
              elapsed_ms: number
              had_errors: boolean
              cancelled: boolean
          }
        | { type: 'error'; message: string }

    // svelte-ignore state_referenced_locally
    let sessionId = $state(params.sessionId)
    let sessionInfo = $state<WebClientSessionInfo | null>(null)
    let phase = $state<SessionPhase | null>(null)
    let notice: string | null = $state(null)
    let sessionNotFound = $state(false)
    let ws = $state<ReconnectingWebSocket | undefined>()
    const connected = $derived(
        phase?.phase === 'connected' && ws?.state === SocketState.Connected,
    )

    let editor: SqlEditor | undefined = $state()
    let draft = $state<{ initial: string; save: (text: string) => void } | null>(
        null,
    )
    let running = $state(false)
    // Raw: deep tracking of up to 5000 x N cells makes every grid click slow
    let result = $state.raw<QueryResult | null>(null)
    let resultTab = $state<'results' | 'messages'>('results')
    const editorHeight = autosave('web-sql:editor-height', 300)[0]

    let databases = $state<string[]>([])
    let currentDatabase = $state('')
    let schema = $state<SQLNamespace>({})

    let nextQueryId = 1
    const pending = new Map<
        number,
        { items: OutputItem[]; resolve: (r: QueryResult) => void }
    >()

    const failedResult = (text: string): QueryResult => ({
        items: [{ kind: 'message', text, isError: true }],
        hadErrors: true,
        cancelled: false,
        elapsedMs: 0,
    })

    function runQuery(text: string): Promise<QueryResult> {
        // The socket drops what is sent while it reconnects, so no answer would come
        if (ws?.state !== SocketState.Connected) {
            return Promise.resolve(failedResult('Not connected to Warpgate.'))
        }
        const id = nextQueryId++
        ws.send(JSON.stringify({ type: 'query', id, sql: text }))
        return new Promise(resolve => pending.set(id, { items: [], resolve }))
    }

    function failPending(text: string) {
        for (const p of pending.values()) {
            p.resolve(failedResult(text))
        }
        pending.clear()
    }

    function onMessage(msg: ServerMessage) {
        switch (msg.type) {
            case 'state': {
                const wasConnected = phase?.phase === 'connected'
                phase = msg
                if (msg.phase === 'connected' && !wasConnected) {
                    void loadDatabases()
                }
                if (msg.phase === 'closed') {
                    ws?.close()
                    failPending('The session has ended.')
                }
                break
            }
            case 'result_set':
                pending.get(msg.query_id)?.items.push({
                    kind: 'set',
                    set: {
                        columns: msg.columns,
                        rows: msg.rows,
                        truncated: msg.truncated,
                    },
                })
                break
            case 'message':
                pending.get(msg.query_id)?.items.push({
                    kind: 'message',
                    text: msg.text,
                    isError: msg.is_error,
                })
                break
            case 'query_done': {
                const p = pending.get(msg.query_id)
                pending.delete(msg.query_id)
                p?.resolve({
                    items: p.items,
                    hadErrors: msg.had_errors,
                    cancelled: msg.cancelled,
                    elapsedMs: msg.elapsed_ms,
                })
                break
            }
            case 'error':
                notice = msg.message
                break
        }
    }

    async function loadDatabases() {
        const r = await runQuery(
            'SELECT name FROM sys.databases WHERE HAS_DBACCESS(name) = 1 ORDER BY name',
        )
        databases = resultSets(r)[0]?.rows.map(row => row[0] ?? '') ?? []
        await refreshCurrentDatabase()
    }

    async function refreshCurrentDatabase() {
        const r = await runQuery('SELECT DB_NAME()')
        const db = resultSets(r)[0]?.rows[0]?.[0] ?? ''
        if (db !== currentDatabase) {
            currentDatabase = db
            void loadSchema()
        }
    }

    /** Tables and columns of the current database, for autocomplete */
    async function loadSchema() {
        // One row per table keeps big databases under the row cap
        const r = await runQuery(`SELECT TABLE_SCHEMA, TABLE_NAME,
    STRING_AGG(CAST(COLUMN_NAME AS nvarchar(max)), NCHAR(31)) WITHIN GROUP (ORDER BY ORDINAL_POSITION)
FROM INFORMATION_SCHEMA.COLUMNS
GROUP BY TABLE_SCHEMA, TABLE_NAME`)
        const namespace: Record<string, Record<string, string[]>> = {}
        for (const [s, table, cols] of resultSets(r)[0]?.rows ?? []) {
            if (s && table) {
                namespace[s] ??= {}
                namespace[s][table] = cols?.split('\u001f') ?? []
            }
        }
        schema = namespace
    }

    async function useDatabase(db: string) {
        const r = await runQuery(`USE ${quoteName(db)}`)
        if (r.hadErrors) {
            result = r
            resultTab = 'messages'
        }
        await refreshCurrentDatabase()
    }

    async function execute(text?: string) {
        if (!connected || running) {
            return
        }
        const query = (text ?? editor?.selectionOrAll() ?? '').trim()
        if (!query) {
            return
        }
        running = true
        try {
            result = await runQuery(query)
            // Like SSMS: grids if there are any, errors flagged on the Messages tab
            resultTab = resultSets(result).length ? 'results' : 'messages'
            if (mayChangeDatabase(query)) {
                await refreshCurrentDatabase()
            }
        } finally {
            running = false
        }
    }

    function cancel() {
        ws?.send(JSON.stringify({ type: 'cancel' }))
    }

    function script(sql: string, run: boolean) {
        editor?.replaceText(sql)
        if (run) {
            void execute(sql)
        }
    }

    function onKeydown(e: KeyboardEvent) {
        if (e.defaultPrevented) {
            return
        }
        if (e.key === 'F5' || (e.key === 'Enter' && (e.ctrlKey || e.metaKey))) {
            e.preventDefault()
            void execute()
        }
    }

    function startSplitterDrag(e: PointerEvent) {
        const startHeight = $editorHeight
        trackDrag(e, (_, dy) =>
            editorHeight.set(
                Math.min(Math.max(80, startHeight + dy), window.innerHeight - 200),
            ),
        )
    }

    async function disconnect() {
        ws?.close()
        if (sessionId) {
            await api.deleteWebSqlSession({ sessionId })
        }
        window.close()
    }

    let destroyed = false

    onMount(async () => {
        try {
            if (!sessionId && params.targetId) {
                const { sessionId: id } = await api.createWebSqlSession({
                    createWebSqlSessionBody: { targetId: params.targetId },
                })
                sessionId = id
                history.replaceState(history.state, '', `#/web-sql/${id}`)
            }
            if (!sessionId) {
                sessionNotFound = true
                return
            }
            sessionInfo = await api.getWebSqlSession({ sessionId })
            // Per tab in sessionStorage, so two tabs on one target keep their own
            // text; a new tab starts from the text saved last on that target
            const targetDraft = autosave(
                `web-sql:editor:${sessionInfo.targetName}`,
                '',
            )[0]
            const tabKey = `warpgate:web-sql:editor-tab:${sessionInfo.targetName}`
            draft = {
                initial: sessionStorage.getItem(tabKey) ?? get(targetDraft),
                save: text => {
                    sessionStorage.setItem(tabKey, text)
                    targetDraft.set(text)
                },
            }
        } catch (e) {
            if (await handleReauthError(e)) {
                return
            }
            notice = await stringifyError(e)
            if (e instanceof ResponseError && e.response.status === 404) {
                sessionNotFound = true
            }
            return
        }
        // The page closed while the requests above ran, after onDestroy
        if (destroyed) {
            return
        }
        ws = new ReconnectingWebSocket({
            url: `wss://${location.host}/@warpgate/api/web-sql/sessions/${sessionId}/stream`,
            onOpen: () => null,
            onMessage: data => onMessage(JSON.parse(data as string)),
        })
        ws.connect()
    })

    $effect(() => {
        if (sessionInfo) {
            document.title = `${sessionInfo.targetName} - SQL`
        }
    })

    $effect(() => {
        if (ws?.state === SocketState.Disconnected) {
            failPending('Disconnected from Warpgate.')
        }
    })

    onDestroy(() => {
        destroyed = true
        ws?.close()
    })

    const sets = $derived(result ? resultSets(result) : [])
    const totalRows = $derived(sets.reduce((n, s) => n + s.rows.length, 0))
</script>

<svelte:window onkeydown={onKeydown} />

<div class="web-sql d-flex flex-column">
    <div class="toolbar d-flex align-items-center gap-2 p-2 border-bottom">
        <strong class="me-2 text-nowrap">
            <Fa icon={faDatabase} fw />
            {sessionInfo?.targetName ?? ''}
        </strong>
        <select
            class="form-select form-select-sm database-select"
            aria-label="Database"
            disabled={!connected || running}
            value={currentDatabase}
            onchange={e => useDatabase(e.currentTarget.value)}
        >
            {#each databases as db (db)}
                <option value={db}>{db}</option>
            {/each}
        </select>
        <Button
            color="success"
            size="sm"
            disabled={!connected || running}
            onclick={() => execute()}
            title="Execute (F5 or Ctrl+Enter). Runs the selection if there is one."
        >
            <Fa icon={faPlay} fw />
            Execute
        </Button>
        {#if running}
            <Button color="danger" size="sm" outline onclick={cancel}>
                <Fa icon={faStop} fw />
                Cancel
            </Button>
        {/if}
        <div class="ms-auto text-nowrap">
            <WebClientStatus {phase} socket={ws} {sessionNotFound} {notice} />
        </div>
        {#if phase?.phase !== 'closed' && !sessionNotFound}
            <Button color="danger" size="sm" onclick={disconnect}>Disconnect</Button>
        {/if}
    </div>

    <div class="d-flex flex-grow-1 min-h-0">
        <nav class="explorer-pane border-end" aria-label="Object explorer">
            <Explorer
                query={runQuery}
                busy={running}
                {databases}
                onRefreshDatabases={loadDatabases}
                onUseDatabase={useDatabase}
                onScript={script}
            />
        </nav>

        <main class="d-flex flex-column flex-grow-1 min-w-0">
            <div class="editor-pane" style:height={`${$editorHeight}px`}>
                {#if draft}
                    <SqlEditor
                        bind:this={editor}
                        initialText={draft.initial}
                        {schema}
                        onChange={text => draft?.save(text)}
                        onExecute={() => execute()}
                    />
                {/if}
            </div>
            <div
                class="splitter"
                role="separator"
                aria-orientation="horizontal"
                aria-label="Resize editor"
                onpointerdown={startSplitterDrag}
            ></div>

            <ul class="nav nav-tabs px-2">
                <li class="nav-item">
                    <button
                        type="button"
                        class="nav-link"
                        class:active={resultTab === 'results'}
                        onclick={() => (resultTab = 'results')}>Results</button
                    >
                </li>
                <li class="nav-item">
                    <button
                        type="button"
                        class="nav-link"
                        class:active={resultTab === 'messages'}
                        onclick={() => (resultTab = 'messages')}
                        >Messages{#if result?.hadErrors}<span
                                class="text-danger"> ●</span
                            >{/if}</button
                    >
                </li>
            </ul>

            <div class="results flex-grow-1 p-2">
                {#if running}
                    <div class="text-muted">Executing query…</div>
                {:else if result && resultTab === 'results'}
                    {#each sets as set, i (i)}
                        <ResultGrid
                            {set}
                            name={`${sessionInfo?.targetName ?? 'result'}-${i + 1}`}
                        />
                        {#if set.truncated}
                            <div class="text-warning small mb-3">
                                Only the first {set.rows.length} rows are shown.
                            </div>
                        {/if}
                    {:else}
                        <div class="text-muted">
                            No results. See the Messages tab.
                        </div>
                    {/each}
                {:else if result}
                    <div class="messages">
                        {#each result.items as item, i (i)}
                            {#if item.kind === 'message'}
                                <div class:text-danger={item.isError}>
                                    {item.text}
                                </div>
                            {/if}
                        {/each}
                        {#if !result.hadErrors && !result.cancelled && !result.items.some(i => i.kind === 'message')}
                            <div>Commands completed successfully.</div>
                        {/if}
                        <div class="mt-2 text-muted">
                            Completed in {result.elapsedMs} ms
                        </div>
                    </div>
                {/if}
            </div>

            {#if result && !running}
                <div class="statusbar small px-2 py-1 border-top">
                    {#if result.cancelled}
                        <span class="text-warning">Query cancelled</span>
                    {:else if result.hadErrors}
                        <span class="text-danger">Query completed with errors</span>
                    {:else}
                        <span class="text-success">Query executed successfully</span>
                    {/if}
                    <span class="text-muted">
                        · {currentDatabase} · {totalRows} rows · {result.elapsedMs} ms
                    </span>
                </div>
            {/if}
        </main>
    </div>
</div>

<style lang="scss">
    :global(body) {
        margin: 0;
        overflow: hidden;
    }

    .web-sql {
        height: 100vh;
    }

    .min-h-0 {
        min-height: 0;
    }

    .min-w-0 {
        min-width: 0;
    }

    .database-select {
        width: auto;
        min-width: 12rem;
    }

    .explorer-pane {
        width: 300px;
        flex-shrink: 0;
        min-height: 0;
    }

    .editor-pane {
        flex-shrink: 0;
        min-height: 80px;
    }

    .splitter {
        height: 6px;
        flex-shrink: 0;
        cursor: row-resize;
        background: var(--bs-border-color);
        opacity: 0.5;

        &:hover {
            opacity: 1;
        }
    }

    .results {
        overflow: auto;
        min-height: 0;
    }

    .messages {
        font-family: var(--bs-font-monospace);
        font-size: 0.85rem;
        white-space: pre-wrap;
    }
</style>
