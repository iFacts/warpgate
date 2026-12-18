import { autosave } from 'common/autosave'
import { logoUrl, preloadImage } from 'common/helpers'
import { derived, writable } from 'svelte/store'
import { api, type Info } from './api'

export const serverInfo = writable<Info | undefined>(undefined)

// IDs of the targets this browser has starred. They are listed first.
export const [favoriteTargets, favoriteTargets$] = autosave<string[]>(
    'favorite-targets',
    [],
)

export function toggleFavoriteTarget(id: string): void {
    favoriteTargets.update(ids =>
        ids.includes(id) ? ids.filter(x => x !== id) : [...ids, id],
    )
}

const RECENT_TARGET_COUNT = 5

// IDs of the targets this browser opened last, newest first
export const [recentTargets] = autosave<string[]>('recent-targets', [])

export function recordRecentTarget(id: string): void {
    recentTargets.update(ids =>
        [id, ...ids.filter(x => x !== id)].slice(0, RECENT_TARGET_COUNT),
    )
}

const [openTargetsInNewTabPreference] = autosave<boolean | null>(
    'target-list:open-in-new-tab',
    null,
)

export const openTargetsInNewTab = derived(
    [openTargetsInNewTabPreference, serverInfo],
    ([$preference, $serverInfo]) => {
        switch ($serverInfo?.openTargetsInNewTab) {
            case 'ForcedOn':
                return true
            case 'ForcedOff':
                return false
            case 'DefaultOff':
                return $preference ?? false
            default:
                return $preference ?? true
        }
    },
)

export const openTargetsInNewTabForced = derived(
    serverInfo,
    $serverInfo =>
        $serverInfo?.openTargetsInNewTab === 'ForcedOn' ||
        $serverInfo?.openTargetsInNewTab === 'ForcedOff',
)

export function setOpenTargetsInNewTab(value: boolean): void {
    openTargetsInNewTabPreference.set(value)
}

export async function reloadServerInfo(): Promise<void> {
    const info = await api.getInfo()
    if (info.logoEtag) {
        await preloadImage(logoUrl(info.logoEtag))
    }
    serverInfo.set(info)
}
