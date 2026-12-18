<script lang="ts">
    import {
        faChevronDown,
        faChevronRight,
        faCode,
        faColumns,
        faDatabase,
        faEllipsisH,
        faEye,
        faFolder,
        faRotate,
        faTable,
    } from '@fortawesome/free-solid-svg-icons'
    import copyTextToClipboard from 'copy-text-to-clipboard'
    import { SvelteMap } from 'svelte/reactivity'
    import Fa from 'svelte-fa'
    import { quoteName, quoteString, type RunQuery, resultSets } from './types'

    interface Props {
        query: RunQuery
        /** A user query is running; the explorer's own wait behind it */
        busy: boolean
        databases: string[]
        onRefreshDatabases: () => void
        onUseDatabase: (db: string) => void
        /** Put text in the editor, and run it if `run` */
        onScript: (sql: string, run: boolean) => void
    }
    let {
        query,
        busy,
        databases,
        onRefreshDatabases,
        onUseDatabase,
        onScript,
    }: Props = $props()

    const loadingText = $derived(
        busy ? 'Waiting for the running query…' : 'Loading…',
    )

    type ObjectKind = 'table' | 'view' | 'procedure' | 'function'
    interface DbObject {
        schema: string
        name: string
        kind: ObjectKind
    }
    interface Column {
        name: string
        type: string
        nullable: boolean
    }

    const FOLDERS: { kind: ObjectKind; label: string }[] = [
        { kind: 'table', label: 'Tables' },
        { kind: 'view', label: 'Views' },
        { kind: 'procedure', label: 'Stored procedures' },
        { kind: 'function', label: 'Functions' },
    ]

    let filter = $state('')
    const objects = new SvelteMap<string, DbObject[] | 'loading'>()
    const openFolders = new SvelteMap<string, boolean>()
    const columns = new SvelteMap<string, Column[] | 'loading'>()
    let menu = $state<{
        x: number
        y: number
        db: string
        object?: DbObject
    } | null>(null)

    const matches = (name: string) =>
        !filter || name.toLowerCase().includes(filter.toLowerCase())

    const fullName = (db: string, o: DbObject) =>
        `${quoteName(db)}.${quoteName(o.schema)}.${quoteName(o.name)}`
    const objectKey = (db: string, o: DbObject) => `${db}\u0000${o.schema}.${o.name}`

    /** The latest request per node. An older answer, or one for a node closed or
     * refreshed meanwhile, is dropped so it can't re-open the node */
    const requests = new Map<string, number>()
    let lastRequest = 0

    async function load<T>(
        map: SvelteMap<string, T | 'loading'>,
        key: string,
        sql: string,
        parse: (rows: (string | null)[][]) => T,
    ): Promise<T | null> {
        const id = ++lastRequest
        requests.set(key, id)
        map.set(key, 'loading')
        const result = await query(sql)
        if (requests.get(key) !== id || map.get(key) !== 'loading') {
            return null
        }
        requests.delete(key)
        const set = resultSets(result)[0]
        if (!set) {
            // Failed (e.g. no connection): closed again, so a click retries
            map.delete(key)
            return null
        }
        const value = parse(set.rows)
        map.set(key, value)
        return value
    }

    function loadObjects(db: string) {
        return load(
            objects,
            db,
            `SELECT TABLE_SCHEMA, TABLE_NAME, CASE TABLE_TYPE WHEN 'VIEW' THEN 'view' ELSE 'table' END
FROM ${quoteName(db)}.INFORMATION_SCHEMA.TABLES
UNION ALL
SELECT ROUTINE_SCHEMA, ROUTINE_NAME, LOWER(ROUTINE_TYPE)
FROM ${quoteName(db)}.INFORMATION_SCHEMA.ROUTINES
ORDER BY 1, 2`,
            rows =>
                rows.map(([schema, name, kind]) => ({
                    schema: schema ?? '',
                    name: name ?? '',
                    kind: kind as ObjectKind,
                })),
        )
    }

    function loadColumns(db: string, o: DbObject): Promise<Column[] | null> {
        return load(
            columns,
            objectKey(db, o),
            `SELECT COLUMN_NAME, DATA_TYPE
    + CASE WHEN CHARACTER_MAXIMUM_LENGTH = -1 THEN '(max)'
        WHEN CHARACTER_MAXIMUM_LENGTH IS NOT NULL THEN '(' + CAST(CHARACTER_MAXIMUM_LENGTH AS varchar) + ')'
        WHEN DATA_TYPE IN ('decimal', 'numeric') THEN '(' + CAST(NUMERIC_PRECISION AS varchar) + ',' + CAST(NUMERIC_SCALE AS varchar) + ')'
        ELSE '' END,
    IS_NULLABLE
FROM ${quoteName(db)}.INFORMATION_SCHEMA.COLUMNS
WHERE TABLE_SCHEMA = ${quoteString(o.schema)} AND TABLE_NAME = ${quoteString(o.name)}
ORDER BY ORDINAL_POSITION`,
            rows =>
                rows.map(([name, type, nullable]) => ({
                    name: name ?? '',
                    type: type ?? '',
                    nullable: nullable === 'YES',
                })),
        )
    }

    function toggleDatabase(db: string) {
        if (objects.has(db)) {
            objects.delete(db)
            requests.delete(db)
        } else {
            void loadObjects(db)
        }
    }

    function toggleObject(db: string, o: DbObject) {
        if (o.kind !== 'table' && o.kind !== 'view') {
            return
        }
        const key = objectKey(db, o)
        if (columns.has(key)) {
            columns.delete(key)
            requests.delete(key)
        } else {
            void loadColumns(db, o)
        }
    }

    function refresh() {
        objects.clear()
        columns.clear()
        requests.clear()
        onRefreshDatabases()
    }

    function openMenu(e: MouseEvent, db: string, object?: DbObject) {
        e.preventDefault()
        e.stopPropagation()
        menu = { x: e.clientX, y: e.clientY, db, object }
    }

    async function scriptSelect(db: string, o: DbObject) {
        const cached = columns.get(objectKey(db, o))
        const cols = Array.isArray(cached) ? cached : await loadColumns(db, o)
        if (!cols) {
            return
        }
        const list = cols.map(c => `    ${quoteName(c.name)}`).join(',\n')
        onScript(`SELECT\n${list}\nFROM ${fullName(db, o)}`, false)
    }

    async function showDefinition(db: string, o: DbObject) {
        // OBJECT_DEFINITION reads the current database; sql_modules is per database
        const result = await query(
            `SELECT definition FROM ${quoteName(db)}.sys.sql_modules WHERE object_id = OBJECT_ID(${quoteString(fullName(db, o))})`,
        )
        const definition = resultSets(result)[0]?.rows[0]?.[0]
        onScript(
            `USE ${quoteName(db)}\nGO\n${definition ?? '-- No definition (encrypted, or no permission)'}`,
            false,
        )
    }

    function scriptExec(db: string, o: DbObject) {
        onScript(`EXEC ${fullName(db, o)}`, false)
    }

    const objectIcon = (kind: ObjectKind) =>
        kind === 'table' ? faTable : kind === 'view' ? faEye : faCode
</script>

<svelte:window
    onclick={() => (menu = null)}
    onkeydown={e => e.key === 'Escape' && (menu = null)}
/>

<div class="explorer d-flex flex-column">
    <div class="d-flex gap-1 p-2 border-bottom">
        <input
            class="form-control form-control-sm"
            type="search"
            placeholder="Filter"
            aria-label="Filter objects"
            bind:value={filter}
        >
        <button
            type="button"
            class="btn btn-sm btn-link"
            title="Refresh"
            aria-label="Refresh"
            onclick={refresh}
        >
            <Fa icon={faRotate} />
        </button>
    </div>

    <div class="tree p-1">
        {#each databases as db (db)}
            {@const dbObjects = objects.get(db)}
            {@const loaded = Array.isArray(dbObjects) ? dbObjects : []}
            {#if matches(db) || loaded.some(o => matches(o.name))}
                <div class="tree-row">
                    <button
                        type="button"
                        class="btn btn-link btn-sm tree-item"
                        onclick={() => toggleDatabase(db)}
                        oncontextmenu={e => openMenu(e, db)}
                    >
                        <Fa icon={dbObjects ? faChevronDown : faChevronRight} fw />
                        <Fa icon={faDatabase} fw />
                        {db}
                    </button>
                    <button
                        type="button"
                        class="btn btn-link btn-sm more"
                        aria-label={`Actions for ${db}`}
                        onclick={e => openMenu(e, db)}
                    >
                        <Fa icon={faEllipsisH} />
                    </button>
                </div>
                {#if dbObjects === 'loading'}
                    <div class="indent-1 text-muted small">{loadingText}</div>
                {:else if dbObjects}
                    {#each FOLDERS as folder (folder.kind)}
                        {@const items = loaded.filter(
                            o => o.kind === folder.kind && matches(o.name),
                        )}
                        {@const folderKey = `${db}\u0000${folder.kind}`}
                        {@const open = openFolders.get(folderKey) ?? (folder.kind === 'table' || !!filter)}
                        <button
                            type="button"
                            class="btn btn-link btn-sm tree-item indent-1"
                            onclick={() => openFolders.set(folderKey, !open)}
                        >
                            <Fa icon={open ? faChevronDown : faChevronRight} fw />
                            <Fa icon={faFolder} fw />
                            {folder.label}
                            <span class="text-muted">({items.length})</span>
                        </button>
                        {#if open}
                            {#each items as o (`${o.schema}.${o.name}`)}
                                {@const key = objectKey(db, o)}
                                {@const cols = columns.get(key)}
                                <div class="tree-row">
                                    <button
                                        type="button"
                                        class="btn btn-link btn-sm tree-item indent-2"
                                        title={`${o.schema}.${o.name}`}
                                        onclick={() => toggleObject(db, o)}
                                        oncontextmenu={e => openMenu(e, db, o)}
                                    >
                                        <Fa icon={objectIcon(o.kind)} fw />
                                        {o.schema}.{o.name}
                                    </button>
                                    <button
                                        type="button"
                                        class="btn btn-link btn-sm more"
                                        aria-label={`Actions for ${o.name}`}
                                        onclick={e => openMenu(e, db, o)}
                                    >
                                        <Fa icon={faEllipsisH} />
                                    </button>
                                </div>
                                {#if cols === 'loading'}
                                    <div class="indent-3 text-muted small">
                                        {loadingText}
                                    </div>
                                {:else if cols}
                                    {#each cols as col (col.name)}
                                        <div
                                            class="indent-3 small column text-truncate"
                                            title={`${col.name} (${col.type}, ${col.nullable ? 'null' : 'not null'})`}
                                        >
                                            <Fa icon={faColumns} fw />
                                            {col.name}
                                            <span class="text-muted">
                                                ({col.type}, {col.nullable
                                                    ? 'null'
                                                    : 'not null'})
                                            </span>
                                        </div>
                                    {/each}
                                {/if}
                            {/each}
                        {/if}
                    {/each}
                {/if}
            {/if}
        {/each}
    </div>
</div>

{#if menu}
    {@const { db, object } = menu}
    <div
        class="context-menu dropdown-menu show"
        style:left={`${menu.x}px`}
        style:top={`${menu.y}px`}
        role="menu"
    >
        {#if !object}
            <button
                type="button"
                class="dropdown-item"
                onclick={() => onUseDatabase(db)}
            >
                Use this database
            </button>
            <button
                type="button"
                class="dropdown-item"
                onclick={() => loadObjects(db)}
            >
                Refresh
            </button>
        {:else if object.kind === 'table' || object.kind === 'view'}
            <button
                type="button"
                class="dropdown-item"
                onclick={() =>
                    onScript(`SELECT TOP (1000) *\nFROM ${fullName(db, object)}`, true)}
            >
                Select top 1000 rows
            </button>
            <button
                type="button"
                class="dropdown-item"
                onclick={() => scriptSelect(db, object)}
            >
                Script as SELECT
            </button>
            {#if object.kind === 'view'}
                <button
                    type="button"
                    class="dropdown-item"
                    onclick={() => showDefinition(db, object)}
                >
                    Show definition
                </button>
            {/if}
        {:else}
            {#if object.kind === 'procedure'}
                <button
                    type="button"
                    class="dropdown-item"
                    onclick={() => scriptExec(db, object)}
                >
                    Script as EXEC
                </button>
            {/if}
            <button
                type="button"
                class="dropdown-item"
                onclick={() => showDefinition(db, object)}
            >
                Show definition
            </button>
        {/if}
        {#if object}
            <button
                type="button"
                class="dropdown-item"
                onclick={() => copyTextToClipboard(fullName(db, object))}
            >
                Copy name
            </button>
        {/if}
    </div>
{/if}

<style lang="scss">
    .explorer {
        height: 100%;
        min-height: 0;
    }

    .tree {
        overflow: auto;
        flex-grow: 1;
    }

    .tree-row {
        display: flex;
        align-items: center;

        .more {
            visibility: hidden;
            padding: 0 0.25rem;
        }

        &:hover .more {
            visibility: visible;
        }
    }

    .tree-item {
        display: block;
        flex-grow: 1;
        min-width: 0;
        text-align: left;
        text-decoration: none;
        white-space: nowrap;
        overflow: hidden;
        text-overflow: ellipsis;
        padding: 0.1rem 0.25rem;
    }

    .indent-1 {
        padding-left: 1.25rem;
    }

    .indent-2 {
        padding-left: 2.5rem;
    }

    .indent-3 {
        padding-left: 3.75rem;
    }

    .column {
        padding-top: 0.1rem;
        padding-bottom: 0.1rem;
    }

    .context-menu {
        position: fixed;
        z-index: 1000;
    }
</style>
