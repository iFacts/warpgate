<script lang="ts">
    import { indentWithTab } from '@codemirror/commands'
    import { MSSQL, type SQLNamespace, sql } from '@codemirror/lang-sql'
    import { Compartment, EditorState, Prec } from '@codemirror/state'
    import { keymap } from '@codemirror/view'
    import { basicSetup, EditorView } from 'codemirror'
    import { onDestroy, onMount } from 'svelte'

    interface Props {
        initialText: string
        /** schema -> table -> columns, for autocomplete */
        schema: SQLNamespace
        onChange: (text: string) => void
        onExecute: () => void
    }
    let { initialText, schema, onChange, onExecute }: Props = $props()

    let host: HTMLDivElement
    let view: EditorView | undefined
    const language = new Compartment()

    function languageFor(namespace: SQLNamespace) {
        return sql({
            dialect: MSSQL,
            schema: namespace,
            defaultSchema: 'dbo',
            upperCaseKeywords: true,
        })
    }

    /** Like SSMS: the selection if there is one, else everything */
    export function selectionOrAll(): string {
        if (!view) {
            return ''
        }
        const { from, to, empty } = view.state.selection.main
        return empty ? view.state.doc.toString() : view.state.sliceDoc(from, to)
    }

    export function replaceText(text: string) {
        view?.dispatch({
            changes: { from: 0, to: view.state.doc.length, insert: text },
            selection: { anchor: text.length },
        })
        view?.focus()
    }

    onMount(() => {
        const run = () => {
            onExecute()
            return true
        }
        view = new EditorView({
            parent: host,
            state: EditorState.create({
                doc: initialText,
                extensions: [
                    Prec.highest(
                        keymap.of([
                            { key: 'Mod-Enter', run },
                            { key: 'F5', run },
                        ]),
                    ),
                    basicSetup,
                    keymap.of([indentWithTab]),
                    language.of(languageFor(schema)),
                    EditorView.updateListener.of(update => {
                        if (update.docChanged) {
                            onChange(update.state.doc.toString())
                        }
                    }),
                    EditorView.theme({
                        '&': {
                            height: '100%',
                            backgroundColor: 'var(--bs-body-bg)',
                            color: 'var(--bs-body-color)',
                        },
                        '.cm-scroller': {
                            fontFamily: 'var(--bs-font-monospace)',
                            fontSize: '0.9rem',
                        },
                        '.cm-gutters': {
                            backgroundColor: 'var(--bs-tertiary-bg)',
                            color: 'var(--bs-secondary-color)',
                            border: 'none',
                        },
                        '.cm-activeLine, .cm-activeLineGutter': {
                            backgroundColor: 'rgba(127, 127, 127, 0.08)',
                        },
                        '&.cm-focused .cm-cursor': {
                            borderLeftColor: 'var(--bs-body-color)',
                        },
                    }),
                ],
            }),
        })
        view.focus()
    })

    $effect(() => {
        view?.dispatch({ effects: language.reconfigure(languageFor(schema)) })
    })

    onDestroy(() => view?.destroy())
</script>

<div class="sql-editor" bind:this={host}></div>

<style lang="scss">
    .sql-editor {
        height: 100%;
        overflow: hidden;
    }
</style>
