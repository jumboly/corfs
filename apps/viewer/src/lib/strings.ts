// Every user-visible string. Another language is another object of the same shape
// (no i18n framework until one is needed).
import type { ErrorKind } from './api';

export const ja = {
  appName: 'CORFS Viewer',
  open: '開く…',
  openTitle: 'アーカイブを開く',
  close: '閉じる',
  welcomeTitle: 'CORFS アーカイブを開く',
  welcomeBody: '「開く…」でファイルを選ぶか、.corfs ファイルをこのウィンドウにドロップしてください。',
  dropHere: 'ここにドロップして開く',
  recent: '最近開いたもの',
  recentEmpty: 'まだありません',
  recentMissing: '見つかりません',
  opening: '開いています…',
  loading: '読み込み中…',
  loadMore: 'さらに表示',
  retry: '再試行',
  expand: '展開',
  collapse: '折りたたむ',

  pathLabel: 'パス',
  pathPlaceholder: 'パスを入力して Enter（例: a/b/c.png）',
  pathNotFound: '見つかりません',
  pathInvalid: 'パスの形式が正しくありません',
  root: 'ルート',
  up: '上の階層へ',

  colName: '名前',
  colKind: '種類',
  colSize: 'サイズ',
  kindFile: 'ファイル',
  kindDir: 'フォルダー',
  emptyDir: 'このフォルダーは空です',
  /** Count while the end has not been reached yet. */
  countAtLeast: (n: string) => `${n}+ 件`,
  count: (n: string) => `${n} 件`,

  caseInsensitive: '大文字・小文字を区別しない',
  caseInsensitiveHint: 'このアーカイブはパスの大文字・小文字を区別しません（ASCII のみ）。表示は格納された表記です。',

  noSelection: 'ファイルを選ぶと、ここに内容と詳細を表示します',
  dirSelected: 'フォルダー',
  previewEmptyFile: '空のファイル',
  previewHeadOnly: (n: string) => `先頭 ${n} のみ表示しています`,
  previewImageLarge: (size: string) => `大きな画像です（${size}）。自動では読み込みません。`,
  previewImageLoad: '画像を読み込む',
  previewImageTooLarge: 'この画像は大きすぎるため表示できません。',
  previewImageError: '画像として表示できませんでした',
  previewText: 'テキスト',
  previewBinary: '16 進ダンプ',
  previewImage: '画像',

  details: '詳細',
  detailPath: 'パス',
  detailSize: 'サイズ',
  detailKind: '種類',
  detailDimensions: '寸法',
  detailPreview: '表示方法',
  bytes: (n: string) => `${n} バイト`,

  archive: 'アーカイブ',
  archiveFile: 'ファイル',
  archiveFiles: 'ファイル数',
  archiveSize: 'サイズ',
  archiveBlocks: 'インデックスブロック数',
  archiveRoot: 'ルートテーブル',
  archiveRootValue: (offset: string, len: string) => `${offset} から ${len}`,
  archiveCase: 'パスの大文字・小文字',
  archiveCaseSensitive: '区別する',
  archiveCaseInsensitive: '区別しない',

  saveAs: '名前を付けて保存…',
  saved: (p: string) => `保存しました: ${p}`,

  archiveChanged: 'アーカイブのファイルが変更されたため、閉じました。もう一度開いてください。',
  dismiss: '閉じる',

  errors: {
    not_found: '見つかりません',
    not_a_directory: 'フォルダーではありません',
    not_a_file: 'ファイルではありません',
    invalid_path: 'パスの形式が正しくありません',
    corrupt: 'CORFS アーカイブではないか、壊れています',
    changed: 'アーカイブのファイルが変更されました',
    unknown_archive: 'アーカイブが開かれていません',
    io: '読み書きに失敗しました',
    internal: '内部エラーが発生しました',
  } satisfies Record<ErrorKind, string>,
};

export type Strings = typeof ja;
export const t: Strings = ja;
