"""Tests for media_formats.py against an installed yt-dlp of the version the app ships.

    uv run --no-project --with yt-dlp==2026.10.26 python src/media/yt_dlp_plugin/test_media_formats.py
"""
import importlib.util
import pathlib
import subprocess
import types
import unittest
from unittest import mock

import yt_dlp

_spec = importlib.util.spec_from_file_location(
    'media_formats', pathlib.Path(__file__).with_name('media_formats.py'))
plugin = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(plugin)

LIMIT = ['-format_whitelist', 'mov,mp3']


def guarded(*command):
    return plugin.guarded(list(command), 'mov,mp3', 'pinned-')


class Guarded(unittest.TestCase):
    def test_ffprobe_reads_media_only(self):
        self.assertEqual(
            guarded(r'C:\tools\ffprobe.exe', '-show_streams', 'file:a.mp3'),
            [r'C:\tools\ffprobe.exe', *LIMIT, '-show_streams', 'file:a.mp3'])

    def test_each_local_input_of_ffmpeg_is_media(self):
        for source in ('a.mp4', 'file:a.mp4', r'\\host\share\a.mp4', 'concat:a|b', 'subfile:a'):
            self.assertEqual(
                guarded('ffmpeg', '-y', '-i', source, '-i', 'b.vtt', 'out.mkv'),
                ['ffmpeg', '-y', *LIMIT, '-i', source, *LIMIT, '-i', 'b.vtt', 'out.mkv'])

    def test_a_named_format_belongs_to_its_own_input(self):
        self.assertEqual(
            guarded('ffmpeg', '-f', 'concat', '-i', 'list', '-i', 'b.mp4', '-f', 'mp4', 'out'),
            ['ffmpeg', '-f', 'concat', '-format_whitelist', 'concat,mov,mp3', '-i', 'list',
             *LIMIT, '-i', 'b.mp4', '-f', 'mp4', 'out'])

    def test_what_is_no_downloaded_file_stays_as_it_is(self):
        for command in (
            ['ffmpeg', '-i', 'https://media.example/a.m3u8', 'out.mp4'],
            ['ffmpeg', '-i', '-', 'out.mp4'],
            ['ffmpeg', '-i', r'C:\work\pinned-1\video.m3u8', 'out.mp4'],
            ['deno', 'run', '-i', 'a.js'],
        ):
            self.assertEqual(guarded(*command), command)


class Step(unittest.TestCase):
    def make(self, *arguments):
        params = yt_dlp.parse_options([*arguments, 'https://media.example/']).ydl_opts
        plugin.SSDownloadFormatsPP(types.SimpleNamespace(params=params), 'mov,mp3', 'pinned-')
        return params

    def test_every_program_starts_through_it(self):
        started = []

        def start(process, command, *remaining, **options):
            started.append(command)

        with mock.patch.object(subprocess.Popen, '__init__', start), \
                mock.patch.object(subprocess.Popen, '__del__', lambda process: None):
            self.make()
            yt_dlp.utils.Popen(['ffprobe', 'a.mp3'])
        self.assertEqual(started, [['ffprobe', *LIMIT, 'a.mp3']])

    def test_finished_entries_of_a_playlist_are_not_kept(self):
        with mock.patch.object(subprocess.Popen, '__init__', subprocess.Popen.__init__):
            without = yt_dlp.parse_options(['https://media.example/']).ydl_opts['extract_flat']
            self.assertTrue(without)
            self.assertEqual(
                self.make('--use-postprocessor', 'SSDownloadFormats:when=playlist')['extract_flat'], without)


if __name__ == '__main__':
    unittest.main()
