import { defaultWindowIcon } from '@tauri-apps/api/app'
import { invoke } from '@tauri-apps/api/core'
import { Menu } from '@tauri-apps/api/menu'
import { TrayIcon } from '@tauri-apps/api/tray'
import { getCurrentWindow } from '@tauri-apps/api/window'
import { ResultAsync, okAsync } from 'neverthrow'
import { match, P } from 'ts-pattern'
import { t } from '~/lib/i18n'
import { say } from './browser'
import type { OptionsView } from '~/messages'
import { COMMANDS, Shortcut, type Action } from './shortcut'

const ID = 'pointshot'

export const show = (view: OptionsView) => {
  location.hash = view
  const window = getCurrentWindow()
  void Promise.all([window.unminimize(), window.show(), window.setFocus()])
}

const run = (action: Action) => {
  void match(action)
    .with('popup', () => invoke('toggle_popup'))
    .otherwise((mode) => invoke('capture', { mode }))
}

// Each of the extension's commands, with its shortcut where one is set; the popup and the library come after the captures.
const menu = () => {
  const shortcuts = Shortcut.all()
  return Menu.new({
    items: [
      ...COMMANDS.flatMap(({ action, description }) => {
        const item = {
          id: action,
          text: t(description),
          ...match(shortcuts[action])
            .with('', () => ({}))
            .otherwise((accelerator) => ({ accelerator })),
          action: () => {
            run(action)
          },
        }
        return match(action)
          .with('popup', () => [{ item: 'Separator' as const }, item])
          .otherwise(() => [item])
      }),
      {
        id: 'library',
        text: t('libraryTitle'),
        action: () => {
          show('library')
        },
      },
      { item: 'Separator' as const },
      {
        id: 'quit',
        text: say('quit'),
        action: () => {
          void invoke('quit')
        },
      },
    ],
  })
}

const make = () =>
  ResultAsync.fromPromise(
    Promise.all([TrayIcon.getById(ID), menu(), defaultWindowIcon()]).then(
      ([existing, menu, icon]) =>
        match(existing)
          .with(P.nonNullable, (existing) =>
            existing.setMenu(menu).then(() => existing),
          )
          .otherwise(() =>
            TrayIcon.new({
              id: ID,
              menu,
              tooltip: 'Pointshot',
              showMenuOnLeftClick: true,
              ...match(icon)
                .with(P.nonNullable, (icon) => ({ icon }))
                .otherwise(() => ({})),
            }),
          ),
    ),
    String,
  )

// The tray, the menu bar on macOS, starts a capture, toggles the popup or brings back the library, which closing only hides.
// A reload of the window, or a new shortcut, finds the tray made before, so it only takes the new menu.
// Linux has one only with an appindicator library installed.
export const tray = () =>
  ResultAsync.fromPromise(invoke<boolean>('tray_supported'), String).andThen(
    (supported) =>
      match(supported)
        .with(true, make)
        .with(false, () => okAsync(null))
        .exhaustive(),
  )
