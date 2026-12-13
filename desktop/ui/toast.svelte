<script lang="ts">
  import { invoke } from '@tauri-apps/api/core'
  import { getCurrentWindow } from '@tauri-apps/api/window'
  import { fromEvent } from 'rxjs'
  import toast from 'svelte-french-toast'
  import { match, P } from 'ts-pattern'
  import Filters from '~/components/filters.svelte'
  import Toaster from '~/components/toaster.svelte'
  import { themeController } from '~/lib/theme-controller'
  import { say } from './browser'

  const id = new URLSearchParams(location.search).get('id')

  // The app opens this window for one capture and closes it once the toast is gone. A click on it opens the capture in the editor.
  toast.success(say('copiedEdit'))

  fromEvent(window, 'click').subscribe(() => {
    match(id)
      .with(P.string.minLength(1), (id) => {
        void invoke('open_shot', { id, view: 'editor' })
        void getCurrentWindow().hide()
      })
      .otherwise(() => undefined)
  })
</script>

<div use:themeController>
  <Toaster />
  <Filters />
</div>

<style lang="scss">
  :global(html),
  :global(body) {
    background: transparent !important;
  }
  :global(.snag-toast) {
    cursor: pointer;
  }
</style>
