import { invoke } from '@tauri-apps/api/core'
import { ResultAsync } from 'neverthrow'
import { DownloadError, StorageError, toError } from '~/lib/errors'
import { ReplyCodec } from '~/lib/reply'
import type { NewShot, Saved, Shot } from '~/lib/shot'
import type { FileDownload } from '~/messages'

export const listShots = () =>
  ReplyCodec.encode(
    ResultAsync.fromPromise(
      invoke<Shot[]>('list_shots'),
      toError(StorageError),
    ),
  )

export const saveShot = (shot: NewShot) =>
  ReplyCodec.encode(
    ResultAsync.fromPromise(
      invoke<Saved>('save_shot', { shot }),
      toError(StorageError),
    ),
  )

export const removeShots = (ids: readonly string[]) =>
  ReplyCodec.encode(
    ResultAsync.fromPromise(
      invoke<string[]>('remove_shots', { ids }),
      toError(StorageError),
    ),
  )

export const shotImageUrl = (id: string) =>
  ReplyCodec.encode(
    ResultAsync.fromPromise(
      invoke<string>('shot_image_url', { id }),
      toError(StorageError),
    ),
  )

// ShotActions sends only downloads with a folder or Save As here, and leaves the rest to a link, which the webview saves in the downloads folder.
export const downloadFile = (file: FileDownload) =>
  ReplyCodec.encode(
    ResultAsync.fromPromise(
      invoke<number>('download', { ...file }),
      toError(DownloadError),
    ),
  )
