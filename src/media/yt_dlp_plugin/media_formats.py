# A downloaded file can be a text that only names other files, a DASH manifest for example. FFmpeg
# and ffprobe would open those, a share of any computer included. This holds each one that yt-dlp
# starts to a list of media formats.
import os
import re
import subprocess

from yt_dlp.postprocessor.common import PostProcessor

_ADDRESS = re.compile(r'(?!file:)[a-z][a-z0-9+.-]+://', re.IGNORECASE)


def guarded(command, formats, manifests):
    """`command` with the formats that each local file may have which FFmpeg or ffprobe reads. What
    lies in a folder whose name starts with `manifests` is no download: the application wrote it."""

    def downloaded(source):
        folder = os.path.basename(os.path.dirname(source))
        return source != '-' and not _ADDRESS.match(source) and not folder.startswith(manifests)

    program = os.path.splitext(os.path.basename(command[0]))[0].lower()
    if program == 'ffprobe':
        return [command[0], '-format_whitelist', formats, *command[1:]]
    if program != 'ffmpeg':
        return command
    result, named = [], None
    for argument, value in zip(command, [*command[1:], None]):
        if argument == '-f':
            named = value
        elif argument == '-i':
            if downloaded(value):
                # The list of files that yt-dlp joins has a format of its own, which it names.
                result += ['-format_whitelist', f'{named},{formats}' if named else formats]
            named = None
        result.append(argument)
    return result


class SSDownloadFormatsPP(PostProcessor):
    """yt-dlp makes it before the first download, and does not start where it cannot."""

    def __init__(self, downloader, formats, manifests):
        super().__init__(downloader)
        # yt-dlp keeps every finished entry of a playlist in memory where a step comes after the
        # playlist, unless it is one of its own. This one needs none of them.
        downloader.params['extract_flat'] = downloader.params.get('extract_flat') or 'discard_in_playlist'
        start = subprocess.Popen.__init__

        def guarded_start(process, args, *remaining, **options):
            if isinstance(args, (list, tuple)):
                args = guarded(args, formats, manifests)
            start(process, args, *remaining, **options)

        subprocess.Popen.__init__ = guarded_start

    def run(self, information):
        return [], information
