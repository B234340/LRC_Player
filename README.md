# LRC Player

歌詞（LRC）の表示に強い、デスクトップ向けの音楽プレイヤーです。
行ごと・文字ごとのタイミングでカラオケのように歌詞を塗りつぶし、音質の調整機能も備えています。
Windows を主な対象とし、macOS と Linux でもソースからビルドして使えます。

*A desktop music player focused on synced lyrics (LRC) — karaoke-style word timing, a desktop
lyrics window, a tap-along lyric timing editor, embedded lyrics (including ID3v2 SYLT), crossfade, playback speed, a sleep timer, play counts, loudness
normalization, a parametric EQ with automatic fitting to a target curve, EQ presets per output device,
loudness-matched (optionally blind) A/B comparison of EQ settings, channel swap / balance / polarity,
low-volume compensation, M3U / M3U8 playlist import and export, and WASAPI exclusive output.
The UI is Japanese by default (English is available).*

![再生画面](docs/images/now_playing.png)

## 主な機能

**歌詞**
- 行単位・文字単位（`<mm:ss.xx>` タグ）の LRC を表示。文字単位はカラオケのように塗りつぶします
- 歌詞のタイミング編集：再生しながら Space キーで行ごとに時刻を記録。歌詞を貼り付けて `.lrc` を新しく作ることもできます
- 曲ファイルに埋め込まれた歌詞（タイミング付き、MP3 の同期歌詞 `SYLT` も）を表示。オフセットを保存すると `.lrc` として書き出します（曲のファイルは変更しません）
- 行単位の LRC も、読みの長さから文字のタイミングを推定して塗りつぶし（表示のみ・ファイルは変更しません）
- 歌詞全体を行単位・文字単位でずらす機能、曲ごとのオフセット
- デスクトップ歌詞：ほかのアプリの上に浮かぶ小さな歌詞ウィンドウ（透明度・アルバムアート・クリック透過）
- 常時表示：時計・歌詞・再生中の曲を、画面を消さずに全画面で表示（Windows と macOS ではスクリーンセーバーにもできる）
- 1 曲に歌詞がいくつもあるときは、使うものを選んで曲ごとに記憶
- LRCLIB からの歌詞取得（オンにしたときだけ）と、歌詞のない曲の一括取得
- 曲の音声から文字タイミングを作る補助ツール [`lrc-align`](tools/lrc_align/README.md)（任意・Python）

**音質**
- 音量の正規化（ReplayGain タグ、なければ EBU R128 で自動測定）
- 10 バンドのグラフィック EQ と、最大 20 フィルターのパラメトリック EQ
- パラメトリック EQ の自動作成：ターゲットと測定データ（.txt / .csv）を読み込み、近づけるフィルターを計算。L/R 別の適用にも対応
- AutoEq / Equalizer APO 形式の読み込みと書き出し（L/R 別の設定にも対応）
- 名前を付けて保存できる EQ プリセットと、出力デバイスごとの EQ の自動切り替え
- 2 つの EQ を音量をそろえて聴き比べる A/B 比較（どちらかを隠すブラインド比較も可）
- クロスフィード、自動ヘッドルーム、ディザー
- 左右の入れ替え（イコライザーの前 / 後）、左右のバランス、極性の反転
- 小音量の補正：アプリの音量を下げたとき、聞こえにくくなる低音と高音を少し持ち上げます（初期状態はオフ）
- WASAPI 排他モード（Windows）と、再生中の信号経路の表示（ビットパーフェクトかどうか）
- ギャップレス再生と、曲間のクロスフェード（2〜12 秒。同じアルバムの曲はギャップレスのまま）
- 再生速度（0.5〜2 倍）とスリープタイマー（15〜120 分後、または曲の終わりで停止）

**ライブラリ**
- フォルダーを登録してスキャン（MP3 / FLAC / WAV / AAC / M4A・ALAC / OGG / AIFF / CAF / MKA）。
  変更は自動で反映し、ライブラリ画面と設定の「再スキャン」ですぐに読み直すこともできます
- ライブラリ・アルバム・アーティスト・プレイリスト・再生キュー、お気に入り
- プレイリストの読み込みと書き出し（M3U / M3U8）
- 再生回数の記録と「最近再生した曲」「よく聴く曲」の自動リスト
- ジャケットがない・小さい曲は、高画質のアルバムアートを iTunes / MusicBrainz から取得して表示（オンにしたときだけ）。
  アルバム一覧や再生キューのサムネイルにも使います
- 設定からライブラリ全体のアルバムアートをまとめて取得することもできます（確認ダイアログ付き・途中で中止可）
- 再生キューの置き換え・クリア、プレイリストの曲の削除や並べ替えなどを、通知の「元に戻す」で取り消し
- 検索と並べ替え、キーボードショートカット、メディアキー、ドラッグ＆ドロップ

<p>
  <img src="docs/images/peq_auto.png" width="62%" alt="パラメトリック EQ の自動作成">
  <img src="docs/images/desktop_lyrics.png" width="36%" alt="デスクトップ歌詞">
</p>

## ダウンロードと起動（Windows）

1. ポータブル版の zip（`LRC_Player-<バージョン>-win64-portable.zip`）を展開します。
2. フォルダー内の `LRCPlayer.exe` を起動します。インストールは不要です。
3. 左のメニュー「フォルダー」で音楽フォルダーを追加すると、ライブラリが作られます。

設定やライブラリは exe と同じフォルダーの `data` に保存されるので、フォルダーごと持ち運べます。
削除するときはフォルダーごと消してください（レジストリは使いません）。

ポータブル版は [開発者向けガイド](docs/development.md#ポータブル版を作る) の手順でソースから作れます。

## 使い方

画面の説明、歌詞ファイルの置き方、音質設定、デスクトップ歌詞、ショートカットなどは
**[ユーザーガイド](docs/guide.md)** にまとめています。

歌詞ファイルは、曲と同じフォルダーに同じ名前で置くのがいちばん簡単です。

```text
Music/
├── 01 夜の駅.flac
└── 01 夜の駅.lrc
```

## プライバシー

- アプリ本体がインターネットに接続するのは、歌詞の取得（LRCLIB）と、高画質のアルバムアートの取得
  （iTunes・MusicBrainz / Cover Art Archive）を使うときだけです。どちらも初期状態でオフです。
- 歌詞の一括取得は実行前に確認を表示します。
  歌詞の取得で送信するのは曲名・アーティスト名・アルバム名・再生時間です（曲名タグのない曲は、ファイル名を曲名として送ります）。
- アルバムアートの取得で送信するのはアルバム名とアーティスト名だけです。
- 任意の補助ツール [`lrc-align`](tools/lrc_align/README.md) は、初回の実行時にモデル（約 0.5 GB）をダウンロードします。
  使わなければ通信は発生しません。
- 再生履歴（再生回数・最近再生した曲）はパソコンの `data` フォルダーに保存するだけで、外部に送信することはありません。
- 不具合を調べるための診断レポートは、選んだ場所にテキストファイルとして保存するだけで、どこにも送信しません。
  曲名・ファイルの場所・ユーザー名などは、初期設定では伏せます。

## 動作環境

- Windows 10 / 11（64bit）、OpenGL 2.0 以上に対応したグラフィックス
- macOS / Linux：ソースからビルドして利用できます（排他モードは Windows のみ）

## ソースからビルド

[Rust](https://www.rust-lang.org/)（1.94 以上）が必要です。

```bash
cargo run --release -p lrc_player_gui
```

Linux から Windows 向けにクロスビルドする方法、テスト、パッケージの作り方は
**[開発者向けガイド](docs/development.md)** を参照してください。

## ドキュメント

- [ユーザーガイド](docs/guide.md)
- [開発者向けガイド](docs/development.md)
- [変更履歴](CHANGELOG.md)
- [lrc-align（文字タイミング生成ツール）](tools/lrc_align/README.md)
- [設計判断の記録（ADR）](docs/ADR/)

## ライセンス

未定です（決まり次第、このリポジトリに LICENSE を追加します）。
