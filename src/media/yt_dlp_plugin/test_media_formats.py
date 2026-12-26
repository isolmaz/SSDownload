"""Tests for media_formats.py against an installed yt-dlp of the version the app ships.

    uv run --no-project --with yt-dlp==2026.10.26 python src/media/yt_dlp_plugin/test_media_formats.py
"""
import gc
import importlib.util
import pathlib
import subprocess
import tempfile
import unittest
from unittest import mock

import yt_dlp
from yt_dlp.downloader import FFmpegFD, HlsFD

_spec = importlib.util.spec_from_file_location(
    'media_formats', pathlib.Path(__file__).with_name('media_formats.py'))
plugin = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(plugin)

LIMIT = ['-format_whitelist', 'mov,mp3']
STREAMED = ['-format_whitelist', 'mov,mp3,hls,dash']
WORK = r'\\?\C:\My Files\work'
FILE = rf'file:{WORK}\a.mp4'
PINNED = 'file:///C:/Local%20Files/pinned-1/'
REFUSED = (
    'file://host/share/a', 'file:////host/share/a', r'file:\\host\share\a', 'FILE://host/share/a',
    r'\\host\share\a', '//host/share/a', r'file:\\?\UNC\host\share\a', r'\\?\UNC\host\share\a',
    'concat:file://host/a', r'concat:\\host\share\a|b', 'Concat:a|b', 'subfile,,start,0,end,0,,:file://host/a',
    'subfile:a', 'crypto+file://host/a', 'crypto:https://media.example/a', 'async:file://host/a',
    'cache:https://media.example/a', 'data:application/x-mpegurl,file://host/a', 'tcp://host/a',
    'udp://host:1', 'rtp://host:1', 'srt://host:1', 'ftp://host/a', 'pipe:0', 'pipe:', 'a.mp4', 'file:a.mp4',
    r'file:C:\Windows\win.ini', rf'file:{WORK}\..\a.mp4', rf'file:{WORK}\folder\a.mp4', rf'{WORK}\a.mp4',
    'file://host/pinned-1/a.m3u8', r'file:\\host\pinned-1\a.m3u8', f'{PINNED}a.m3u8',
    'file:C:/Local%20Files/pinned-1/../a.m3u8', 'file:C:/Local%20Files/pinned-2/a.m3u8', '-i', '',
)


def guarded(*command):
    return plugin.guarded(list(command), 'mov,mp3', WORK.lower(), PINNED)


class Guarded(unittest.TestCase):
    def test_ffprobe_reads_media_only(self):
        self.assertEqual(
            guarded(r'C:\tools\ffprobe.exe', '-show_streams', FILE),
            [r'C:\tools\ffprobe.exe', *LIMIT, '-show_streams', FILE])
        self.assertEqual(guarded('ffprobe', '-bsfs'), ['ffprobe', '-bsfs'])

    def test_each_local_input_of_ffmpeg_is_media(self):
        captions = rf'file:{WORK}\b.vtt'
        self.assertEqual(
            guarded('ffmpeg', '-y', '-i', FILE, '-i', captions, 'out.mkv'),
            ['ffmpeg', '-y', *LIMIT, '-i', FILE, *LIMIT, '-i', captions, 'out.mkv'])

    def test_a_named_format_belongs_to_its_own_input(self):
        files = rf'file:{WORK}\a.mp4.concat'
        self.assertEqual(
            guarded('ffmpeg', '-f', 'concat', '-i', files, '-i', FILE, '-f', 'mp4', 'out'),
            ['ffmpeg', '-f', 'concat', '-format_whitelist', 'concat,mov,mp3', '-i', files,
             *LIMIT, '-i', FILE, '-f', 'mp4', 'out'])

    def test_an_address_on_the_web_is_media_or_a_manifest_of_it(self):
        for address in ('https://media.example/a.m3u8', 'http://media.example/a.mpd'):
            self.assertEqual(
                guarded('ffmpeg', '-i', address, 'out.mp4'),
                ['ffmpeg', *STREAMED, '-i', address, 'out.mp4'])
        for scheme in ('rtmp', 'rtmps', 'rtmpe', 'rtmpt', 'rtmpte', 'rtmpts'):
            address = f'{scheme}://media.example/live'
            self.assertEqual(
                guarded('ffmpeg', '-i', address, 'out.flv'), ['ffmpeg', *LIMIT, '-i', address, 'out.flv'])

    def test_every_other_address_is_refused(self):
        for source in REFUSED:
            for command in (
                ['ffmpeg', '-i', source, 'out.mp4'],
                ['ffmpeg', '-i', 'https://media.example/a.m3u8', '-i', source, 'out.mp4'],
                ['ffmpeg', '-rtmp_swfverify', source, '-i', 'rtmp://media.example/a', 'out.flv'],
                *([] if source in ('', '-i') else [['ffprobe', '-show_streams', source]]),
            ):
                with self.subTest(command=command), self.assertRaises(PermissionError):
                    guarded(*command)

    def test_what_is_no_downloaded_file_stays_as_it_is(self):
        for command in (
            ['ffmpeg', '-i', '-', 'out.mp4'],
            ['ffmpeg', '-i', 'file:C:/Local%20Files/pinned-1/manifest-0.m3u8', 'out.mp4'],
            ['deno', 'run', '-i', 'a.js'],
        ):
            self.assertEqual(guarded(*command), command)

    def test_without_a_folder_of_the_application_no_manifest_is_its_own(self):
        with self.assertRaises(PermissionError):
            plugin.guarded(['ffmpeg', '-i', 'file:C:/pinned-1/manifest-0.m3u8', 'out'], 'mov', WORK.lower(), '')


class Step(unittest.TestCase):
    """The step as yt-dlp makes it, with every program that is started in `started`."""

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        # A download that breaks off leaves its file open.
        self.addCleanup(gc.collect)
        self.work = pathlib.Path(folder.name, 'work')
        self.pinned = pathlib.Path(folder.name, 'pinned')
        self.work.mkdir()
        self.pinned.mkdir()
        self.started = []

        def start(process, command, *remaining, **options):
            self.started.append(command)
            raise FileNotFoundError('no program is started')

        for name, replacement in (('__init__', start), ('__del__', lambda process: None)):
            patch = mock.patch.object(subprocess.Popen, name, replacement)
            patch.start()
            self.addCleanup(patch.stop)

    def make(self, *arguments):
        params = yt_dlp.parse_options([
            *arguments, '--quiet', '--no-warnings', '--output', str(self.work / 'media.%(ext)s'), 'https://media.example/',
        ]).ydl_opts
        downloader = yt_dlp.YoutubeDL({**params, 'postprocessors': []})
        self.addCleanup(downloader.close)
        address = f'{self.pinned.as_uri()}/'.encode().hex()
        plugin.SSDownloadFormatsPP(downloader, 'mov,mp3', address)
        self.started.clear()
        return downloader

    def test_every_program_starts_through_it(self):
        downloader = self.make()
        media = f'file:{self.work / "a.mp3"}'
        with self.assertRaises(FileNotFoundError):
            yt_dlp.utils.Popen(['ffprobe', media])
        self.assertEqual(self.started, [['ffprobe', *LIMIT, media]])
        self.assertIsNotNone(downloader)

    def test_a_live_stream_starts_ffmpeg_only_on_an_address_of_the_web(self):
        downloader = self.make('--enable-file-urls')

        def record(address, **more):
            self.started.clear()
            information = {'id': 'a', 'title': 'a', 'ext': 'mp4', 'protocol': 'm3u8', 'is_live': True, **more}
            if address:
                information['url'] = address
            with mock.patch.object(FFmpegFD, 'available', lambda path=None: True), \
                    mock.patch('yt_dlp.postprocessor.ffmpeg.FFmpegPostProcessor.available', True), \
                    mock.patch('yt_dlp.postprocessor.ffmpeg.FFmpegPostProcessor.executable', 'ffmpeg'), \
                    mock.patch('yt_dlp.postprocessor.ffmpeg.FFmpegPostProcessor.check_version', lambda step: True), \
                    self.assertRaises(OSError) as raised:
                FFmpegFD(downloader, downloader.params).real_download(
                    str(self.work / 'media.mp4'), information)
            return type(raised.exception)

        web = 'https://media.example/a.m3u8'
        for address in (web, 'rtmp://media.example/a', f'{self.pinned.as_uri()}/manifest-0.m3u8'):
            self.assertIs(record(address), FileNotFoundError, address)
            self.assertEqual(len(self.started), 1, address)
        for address in ('file://host/share/a', r'file:\\host\share\a', 'concat:file://host/a', 'tcp://host/a',
                        r'\\host\share\a', f'file://host/{self.pinned.name}/manifest-0.m3u8'):
            with self.subTest(address=address):
                self.assertIs(record(address), PermissionError)
                video, audio = ({'url': url, 'protocol': 'm3u8'} for url in (web, address))
                self.assertIs(record(None, requested_formats=[video, audio]), PermissionError)
                self.assertEqual(self.started, [])

    def test_a_playlist_beside_the_manifests_of_the_application_opens_no_file(self):
        downloader = self.make('--enable-file-urls', '--skip-unavailable-fragments', '--retries', '0')
        share = self.pinned.parent / 'share'
        share.mkdir()
        for folder in (share, self.pinned):
            (folder / 'segment').write_bytes(b'WEBVTT\n\n00:01.000 --> 00:02.000\nsecret\n')
        self.assertIn(b'secret', downloader.urlopen(f'{self.pinned.as_uri()}/segment').read())
        for address in (f'{share.as_uri()}/segment', f'{self.pinned.as_uri()}/../share/segment'):
            playlist = f'#EXTM3U\n#EXTINF:1,\n{address}\n#EXT-X-ENDLIST\n'
            captions = {'url': 'https://media.example/a.m3u8', 'hls_media_playlist_data': playlist,
                        'ext': 'vtt', 'protocol': 'm3u8_native'}
            with self.subTest(address=address), self.assertRaises(PermissionError):
                HlsFD(downloader, downloader.params).real_download(str(self.work / 'media.en.vtt'), captions)

    def test_finished_entries_of_a_playlist_are_not_kept(self):
        without = yt_dlp.parse_options(['https://media.example/']).ydl_opts['extract_flat']
        self.assertTrue(without)
        self.assertEqual(
            self.make('--use-postprocessor', 'SSDownloadFormats:when=playlist').params['extract_flat'], without)


if __name__ == '__main__':
    unittest.main()
