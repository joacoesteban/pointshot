<script lang="ts">
  import { invoke } from '@tauri-apps/api/core'
  import { ResultAsync } from 'neverthrow'
  import toast from 'svelte-french-toast'
  import Row from '~/components/options/row.svelte'
  import Toggle from '~/components/toggle.svelte'
  import { t } from '~/lib/i18n'
  import { say } from './browser'

  let launchAtLogin = $state(false)
  let showInDock = $state(false)
  let freezeFrame = $state(false)
  let macos = $state(false)

  void ResultAsync.fromPromise(invoke<boolean>('autostart_enabled'), String).map(
    (enabled) => {
      launchAtLogin = enabled
    },
  )

  void ResultAsync.fromPromise(invoke<boolean>('get_freeze_frame'), String).map(
    (enabled) => {
      freezeFrame = enabled
    },
  )

  void ResultAsync.fromPromise(invoke<boolean>('is_macos'), String).map(
    (isMac) => {
      macos = isMac
      if (isMac) {
        void ResultAsync.fromPromise(
          invoke<boolean>('get_show_in_dock'),
          String,
        ).map((show) => {
          showInDock = show
        })
      }
    },
  )

  const toggleLaunchAtLogin = () => {
    const next = !launchAtLogin
    launchAtLogin = next
    void ResultAsync.fromPromise(
      invoke('set_autostart', { enabled: next }),
      String,
    ).mapErr(() => {
      launchAtLogin = !next
      toast.error(t('settingNotSaved'))
    })
  }

  const toggleShowInDock = () => {
    const next = !showInDock
    showInDock = next
    void ResultAsync.fromPromise(
      invoke('set_show_in_dock', { show: next }),
      String,
    ).mapErr(() => {
      showInDock = !next
      toast.error(t('settingNotSaved'))
    })
  }

  const toggleFreezeFrame = () => {
    const next = !freezeFrame
    freezeFrame = next
    void ResultAsync.fromPromise(
      invoke('set_freeze_frame', { enabled: next }),
      String,
    ).mapErr(() => {
      freezeFrame = !next
      toast.error(t('settingNotSaved'))
    })
  }
</script>

<section>
  <h2 class="blend">{say('sectionDesktop')}</h2>
  <Row title={say('freezeFrame')} help={say('freezeFrameHelp')}>
    <Toggle
      checked={freezeFrame}
      title={say('freezeFrame')}
      onclick={toggleFreezeFrame} />
  </Row>
  <Row title={say('launchAtLogin')} help={say('launchAtLoginHelp')}>
    <Toggle
      checked={launchAtLogin}
      title={say('launchAtLogin')}
      onclick={toggleLaunchAtLogin} />
  </Row>
  {#if macos}
    <Row title={say('showInDock')} help={say('showInDockHelp')}>
      <Toggle
        checked={showInDock}
        title={say('showInDock')}
        onclick={toggleShowInDock} />
    </Row>
  {/if}
</section>

<style lang="scss">
  h2 {
    margin: 0 0 8px;
    font-size: 1.5em;
    font-weight: 700;
  }
</style>
