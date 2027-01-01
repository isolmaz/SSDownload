# A site can name any address as its media, and a downloaded file can be a text that only names other
# files, a DASH manifest for example. FFmpeg and ffprobe would open those, a share of any computer
# included. This holds each one that yt-dlp starts to the web and to the files of the download, and
# to a list of media formats.
import os
import re
import subprocess
import urllib.parse

from yt_dlp.postprocessor.common import PostProcessor

_WEB = re.compile(r'(https?|rtmp(?:e|s|t|te|ts)?)://', re.IGNORECASE)
_REFUSED = 'The media source names an address that is not on the web; it was not opened for safety'


def written_by_the_app(address, manifests):
    """Whether `address` is that of a file in the folder of the application at `manifests`."""
    return bool(manifests and address.startswith(manifests)
                and re.fullmatch(r'[\w.-]+', address[len(manifests):]))


def guarded(command, formats, folder, manifests):
    """`command` with the formats that each input may have which FFmpeg or ffprobe reads: an address
    on the web, or a file of the download, which yt-dlp names `file:<path in folder>`. A manifest of
    the application stays as it is, and any other input is refused."""

    def limited(source, named=None):
        if source == '-' or written_by_the_app(source, re.sub('^file:///', 'file:', manifests or '')):
            return []
        web = _WEB.match(source)
        if not web and not (source.startswith('file:')
                            and os.path.normcase(os.path.dirname(source[5:])) == folder):
            raise PermissionError(_REFUSED)
        # A live stream is a manifest, whose addresses FFmpeg itself holds to the web.
        streamed = web and web[1].lower().startswith('http')
        accepted = f'{formats},hls,dash' if streamed else formats
        return ['-format_whitelist', f'{named},{accepted}' if named else accepted]

    program = os.path.splitext(os.path.basename(command[0]))[0].lower()
    if program == 'ffprobe':
        source = command[-1]
        limit = [] if source.startswith('-') else limited(source)
        return [command[0], *limit, *command[1:]]
    if program != 'ffmpeg':
        return command
    result, named = [], None
    for argument, value in zip(command, [*command[1:], None]):
        if argument == '-f':
            named = value
        elif argument == '-i':
            # The list of files that yt-dlp joins has a format of its own, which it names.
            result += limited(value, named)
            named = None
        elif argument == '-rtmp_swfverify':
            limited(value)
        result.append(argument)
    return result


class SSDownloadFormatsPP(PostProcessor):
    """yt-dlp makes it before the first download, and does not start where it cannot."""

    def __init__(self, downloader, formats, manifests=''):
        """`manifests` is the address, in hexadecimal digits, of the folder that holds the files the
        application gives yt-dlp by their address."""
        super().__init__(downloader)
        # yt-dlp keeps every finished entry of a playlist in memory where a step comes after the
        # playlist, unless it is one of its own. This one needs none of them.
        downloader.params['extract_flat'] = downloader.params.get('extract_flat') or 'discard_in_playlist'
        manifests = bytes.fromhex(manifests).decode()
        folder = os.path.normcase(os.path.dirname(downloader.prepare_filename({})))
        start, open_address = subprocess.Popen.__init__, downloader.urlopen

        def guarded_start(process, args, *remaining, **options):
            if isinstance(args, (list, tuple)):
                args = guarded(args, formats, folder, manifests)
            start(process, args, *remaining, **options)

        # Where the application gives yt-dlp a manifest, yt-dlp opens every address of a file, and a
        # playlist of subtitles can name one.
        def guarded_open(request):
            address = request if isinstance(request, str) else request.url
            if urllib.parse.urlparse(address).scheme == 'file' and not written_by_the_app(address, manifests):
                raise PermissionError(_REFUSED)
            return open_address(request)

        subprocess.Popen.__init__ = guarded_start
        downloader.urlopen = guarded_open

    def run(self, information):
        return [], information
