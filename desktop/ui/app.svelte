<script lang="ts">
  import { invoke } from '@tauri-apps/api/core'
  import { listen } from '@tauri-apps/api/event'
  import { ResultAsync } from 'neverthrow'
  import toast from 'svelte-french-toast'
  import { match, P } from 'ts-pattern'
  import Button from '~/components/button.svelte'
  import Options from '~/components/options.svelte'
  import { t } from '~/lib/i18n'
  import type { Shot } from '~/lib/shot'
  import type { Opening } from '~/lib/shot-viewer'
  import type { OptionsView } from '~/messages'
  import DesktopSettings from './desktop-settings.svelte'
  import Permissions from './permissions.svelte'
  import ShortcutDialog from './shortcut-dialog.svelte'

  type OpenShot = {
    readonly id: string
    readonly view: 'preview' | 'editor'
  }

  type Pending = {
    readonly view: OptionsView | null
    readonly openShot: OpenShot | null
    readonly failed: string | null
    readonly permissions: boolean
  }

  let opening = $state.raw<Opening | null>(null)

  const openShot = ({ id, view }: OpenShot) => {
    location.hash = 'library'
    void ResultAsync.fromPromise(
      invoke<Shot | null>('get_shot', { id }),
      String,
    ).map((shot) => {
      opening = match(shot)
        .with(P.nonNullable, (shot) => ({ shot, view }))
        .otherwise(() => null)
    })
  }

  const drainPending = () => {
    void ResultAsync.fromPromise(
      invoke<Pending | null>('take_pending'),
      String,
    ).map((pending) => {
      match(pending)
        .with(P.nonNullable, ({ view, openShot: target, failed }) => {
          match(view)
            .with(P.string, (view) => {
              location.hash = view
            })
            .otherwise(() => undefined)
          match(target)
            .with(P.nonNullable, openShot)
            .otherwise(() => undefined)
          match(failed)
            .with(P.string, (error) => {
              toast.error(t('couldNotSnag', error))
            })
            .otherwise(() => undefined)
        })
        .otherwise(() => undefined)
    })
  }

  drainPending()

  // Rust saves captures directly to disk and bumps shotsRevision; the library refreshes on that change.
  void listen<string>('captured', () => {
    toast.success(t('copied'))
  })

  void listen('pending', drainPending)

  // The options page reloads the shortcuts once the promise its button got settles.
  let recording = $state<(() => void) | null>(null)

  const changeShortcut = () =>
    new Promise<void>((resolve) => {
      recording = resolve
    })
</script>

<Options
  onchangeshortcuts={changeShortcut}
  {opening}
  onopened={() => {
    opening = null
  }}>
  {#snippet toolbar()}
    <Button
      size="lg"
      opaque
      icon="cameraViewfinder"
      onclick={() => {
        void invoke('capture', { mode: 'element' })
      }}>
      {t('snag')}
    </Button>
  {/snippet}
  {#snippet notice()}
    <Permissions />
    {#if recording}
      <ShortcutDialog
        onclose={() => {
          recording?.()
          recording = null
        }} />
    {/if}
  {/snippet}
  {#snippet desktop()}
    <DesktopSettings />
  {/snippet}
</Options>
