<script lang="ts">
    import { faCopy, faDownload } from '@fortawesome/free-solid-svg-icons'
    import {
        Button,
        Modal,
        ModalBody,
        ModalFooter,
    } from '@sveltestrap/sveltestrap'
    import copyTextToClipboard from 'copy-text-to-clipboard'
    import Fa from 'svelte-fa'
    import { type ResultSet, toCsv, toTsv } from './types'

    interface Props {
        set: ResultSet
        name: string
    }
    let { set, name }: Props = $props()

    interface Cell {
        r: number
        c: number
    }
    let anchor = $state<Cell | null>(null)
    let focus = $state<Cell | null>(null)
    let viewing = $state<{ column: string; value: string | null } | null>(
        null,
    )
    let copied = $state(false)

    const lastRow = $derived(set.rows.length - 1)
    const lastColumn = $derived(set.columns.length - 1)
    const range = $derived(
        anchor && focus
            ? {
                  r1: Math.min(anchor.r, focus.r),
                  r2: Math.max(anchor.r, focus.r),
                  c1: Math.min(anchor.c, focus.c),
                  c2: Math.max(anchor.c, focus.c),
              }
            : null,
    )

    // Widths from the header and a sample of values, then draggable
    // svelte-ignore state_referenced_locally
    let widths = $state(
        set.columns.map((column, c) => {
            const sample = set.rows.slice(0, 50).map(r => (r[c] ?? 'NULL').length)
            const chars = Math.max(column.length, ...sample, 4)
            return Math.min(chars * 8 + 20, 420)
        }),
    )

    function select(r: number, c: number, e: MouseEvent) {
        if (e.shiftKey && anchor) {
            focus = { r, c }
        } else {
            anchor = { r, c }
            focus = { r, c }
        }
    }

    function selectRow(r: number, e: MouseEvent) {
        if (e.shiftKey && anchor) {
            focus = { r, c: lastColumn }
        } else {
            anchor = { r, c: 0 }
            focus = { r, c: lastColumn }
        }
    }

    function selectColumn(c: number, e: MouseEvent) {
        // The end of a column resize drag lands here too
        if ((e.target as HTMLElement).classList.contains('resizer')) {
            return
        }
        if (e.shiftKey && anchor) {
            anchor = { r: 0, c: anchor.c }
            focus = { r: lastRow, c }
        } else {
            anchor = { r: 0, c }
            focus = { r: lastRow, c }
        }
    }

    function selectAll() {
        anchor = { r: 0, c: 0 }
        focus = { r: lastRow, c: lastColumn }
    }

    function inRange(r: number, c: number) {
        return (
            !!range &&
            r >= range.r1 &&
            r <= range.r2 &&
            c >= range.c1 &&
            c <= range.c2
        )
    }

    function copy(withHeaders: boolean) {
        const r = range ?? { r1: 0, r2: lastRow, c1: 0, c2: lastColumn }
        const rows = set.rows
            .slice(r.r1, r.r2 + 1)
            .map(row => row.slice(r.c1, r.c2 + 1))
        if (withHeaders) {
            rows.unshift(set.columns.slice(r.c1, r.c2 + 1))
        }
        copyTextToClipboard(toTsv(rows))
        copied = true
        setTimeout(() => (copied = false), 1200)
    }

    function saveCsv() {
        const blob = new Blob([`\uFEFF${toCsv(set.columns, set.rows)}`], {
            type: 'text/csv;charset=utf-8',
        })
        const a = document.createElement('a')
        a.href = URL.createObjectURL(blob)
        a.download = `${name}.csv`
        a.click()
        URL.revokeObjectURL(a.href)
    }

    function onKeydown(e: KeyboardEvent) {
        if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'c') {
            e.preventDefault()
            copy(e.shiftKey)
        } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'a') {
            e.preventDefault()
            selectAll()
        }
    }

    function startResize(c: number, e: PointerEvent) {
        e.preventDefault()
        e.stopPropagation()
        const startX = e.clientX
        const startWidth = widths[c] ?? 100
        const move = (m: PointerEvent) => {
            widths[c] = Math.max(40, startWidth + m.clientX - startX)
        }
        const up = () => {
            window.removeEventListener('pointermove', move)
            window.removeEventListener('pointerup', up)
        }
        window.addEventListener('pointermove', move)
        window.addEventListener('pointerup', up)
    }
</script>

<div class="result-set mb-3">
    <div class="grid-toolbar d-flex gap-1 mb-1">
        <Button
            size="sm"
            color="link"
            title="Copy the selection, or everything, with column names (Ctrl+Shift+C)"
            onclick={() => copy(true)}
        >
            <Fa icon={faCopy} fw />
            {copied ? 'Copied' : 'Copy with headers'}
        </Button>
        <Button size="sm" color="link" onclick={saveCsv}>
            <Fa icon={faDownload} fw /> Save as CSV
        </Button>
    </div>
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <div
        class="grid-wrapper"
        tabindex="0"
        role="grid"
        aria-label="Result set"
        onkeydown={onKeydown}
    >
        <table class="table table-sm table-bordered mb-0">
            <colgroup>
                <col class="row-number-col">
                {#each widths as width, c (c)}
                    <col style:width={`${width}px`}>
                {/each}
            </colgroup>
            <thead>
                <tr>
                    <th class="row-number" onclick={selectAll}></th>
                    {#each set.columns as column, c (c)}
                        <th
                            class:selected={range &&
                                c >= range.c1 &&
                                c <= range.c2}
                            onclick={e => selectColumn(c, e)}
                            title={column}
                        >
                            {column || '(No column name)'}
                            <span
                                class="resizer"
                                role="separator"
                                aria-orientation="vertical"
                                onpointerdown={e => startResize(c, e)}
                            ></span>
                        </th>
                    {/each}
                </tr>
            </thead>
            <tbody>
                {#each set.rows as row, r (r)}
                    <tr>
                        <td
                            class="row-number text-muted"
                            onclick={e => selectRow(r, e)}>{r + 1}</td
                        >
                        {#each row as cell, c (c)}
                            <td
                                class:null={cell === null}
                                class:selected={inRange(r, c)}
                                onclick={e => select(r, c, e)}
                                ondblclick={() =>
                                    (viewing = {
                                        column: set.columns[c] ?? '',
                                        value: cell,
                                    })}
                            >
                                {cell ?? 'NULL'}
                            </td>
                        {/each}
                    </tr>
                {/each}
            </tbody>
        </table>
    </div>
</div>

<Modal isOpen={!!viewing} toggle={() => (viewing = null)} size="lg">
    {#if viewing}
        <ModalBody>
            <div class="mb-2"><strong>{viewing.column || '(No column name)'}</strong></div>
            <pre class="cell-value">{viewing.value ?? 'NULL'}</pre>
        </ModalBody>
        <ModalFooter>
            <Button
                color="secondary"
                onclick={() => copyTextToClipboard(viewing?.value ?? '')}
            >
                <Fa icon={faCopy} fw /> Copy
            </Button>
            <Button color="primary" onclick={() => (viewing = null)}>
                Close
            </Button>
        </ModalFooter>
    {/if}
</Modal>

<style lang="scss">
    .grid-wrapper {
        overflow: auto;
        max-height: 60vh;
        outline: none;
    }

    table {
        table-layout: fixed;
        width: max-content;
        font-size: 0.85rem;
        user-select: none;
        cursor: cell;

        th {
            position: sticky;
            top: 0;
            z-index: 1;
            background: var(--bs-tertiary-bg);
            white-space: nowrap;
            overflow: hidden;
            text-overflow: ellipsis;
            cursor: s-resize;
        }

        td {
            white-space: pre;
            overflow: hidden;
            text-overflow: ellipsis;
        }

        .row-number-col {
            width: 3.5rem;
        }

        .row-number {
            text-align: right;
            cursor: e-resize;
            background: var(--bs-tertiary-bg);
        }

        .null {
            font-style: italic;
            opacity: 0.6;
        }

        .selected {
            background: rgba(var(--bs-primary-rgb), 0.25);
        }
    }

    .resizer {
        position: absolute;
        top: 0;
        right: 0;
        width: 6px;
        height: 100%;
        cursor: col-resize;
    }

    .cell-value {
        white-space: pre-wrap;
        word-break: break-word;
        max-height: 60vh;
        overflow: auto;
    }
</style>
