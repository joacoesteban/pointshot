<script lang="ts">
  import { invoke } from '@tauri-apps/api/core'
  import { getCurrentWindow } from '@tauri-apps/api/window'
  import { match, P } from 'ts-pattern'
  import Symbol from '~/components/symbol.svelte'
  import { themeController } from '~/lib/theme-controller'
  import { say } from './browser'

  const currentWindow = getCurrentWindow()
  const id = new URLSearchParams(location.search).get('id')

  const fullUrl = match(id)
    .with(P.string.minLength(1), (shotId) => {
      const origin = match(navigator.userAgent.includes('Windows'))
        .with(true, () => 'http://shot.localhost')
        .with(false, () => 'shot://localhost')
        .exhaustive()
      return `${origin}/full/${encodeURIComponent(shotId)}`
    })
    .otherwise(() => null)

  let copied = $state(false)

  const close = () => {
    void currentWindow.close()
  }

  const copy = () => {
    match(id)
      .with(P.string.minLength(1), (shotId) => {
        void invoke('toast_copy', { id: shotId })
          .then(() => {
            copied = true
            setTimeout(() => {
              copied = false
            }, 1200)
          })
          .catch(() => undefined)
      })
      .otherwise(() => undefined)
  }

  const annotate = () => {
    match(id)
      .with(P.string.minLength(1), (shotId) => {
        void invoke('open_shot', { id: shotId, view: 'editor' })
        close()
      })
      .otherwise(() => undefined)
  }

  // Double-click closes on the second mousedown before startDragging() can hand the press to the OS window-move loop.
  const onmousedown = ({ target, button, detail }: MouseEvent) => {
    if (
      button !== 0 ||
      (target instanceof Element && target.closest('button'))
    ) {
      return
    }
    if (detail >= 2) {
      close()
      return
    }
    void currentWindow.startDragging()
  }
</script>

<div use:themeController class="pin" role="presentation" {onmousedown}>
  {#if fullUrl}
    <img class="shot" src={fullUrl} alt="" draggable="false" />
  {/if}
  <div class="toolbar">
    <button
      type="button"
      class="tool"
      class:done={copied}
      title={say('copy')}
      aria-label={say('copy')}
      onclick={copy}>
      <Symbol
        name={match(copied)
          .with(true, () => 'checkmark' as const)
          .with(false, () => 'docOnDoc' as const)
          .exhaustive()}
        size="13px" />
    </button>
    <button
      type="button"
      class="tool"
      title={say('annotate')}
      aria-label={say('annotate')}
      onclick={annotate}>
      <Symbol name="pencil" size="13px" />
    </button>
    <button
      type="button"
      class="tool"
      title={say('unpin')}
      aria-label={say('unpin')}
      onclick={close}>
      <Symbol name="xMark" size="13px" />
    </button>
  </div>
</div>

<style lang="scss">
  :global(html),
  :global(body) {
    background: transparent !important;
    margin: 0;
    padding: 0;
    overflow: hidden;
  }

  .pin {
    position: relative;
    width: 100vw;
    height: 100vh;
    border-radius: 10px;
    overflow: hidden;
    background: oklch(var(--b1) / 0.15);
    border: 1px solid rgb(255 255 255 / 0.22);
    box-sizing: border-box;
    cursor: grab;
    user-select: none;

    &:active {
      cursor: grabbing;
    }

    &:hover .toolbar {
      opacity: 1;
    }
  }

  .shot {
    width: 100%;
    height: 100%;
    object-fit: contain;
    display: block;
    pointer-events: none;
  }

  .toolbar {
    position: absolute;
    top: 8px;
    right: 8px;
    display: flex;
    gap: 4px;
    padding: 4px;
    border-radius: 10px;
    background: rgb(16 16 20 / 0.8);
    border: 1px solid rgb(255 255 255 / 0.16);
    opacity: 0;
    transition: opacity 0.14s linear;
  }

  .tool {
    width: 24px;
    height: 24px;
    padding: 0;
    border: none;
    border-radius: 6px;
    background: transparent;
    color: #fff;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    cursor: pointer;

    &:hover {
      background: rgb(255 255 255 / 0.18);
    }

    &.done {
      color: hsl(150 80% 56%);
    }
  }
</style>
