import 'dart:io';
import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:vdl/features/download/download_engine.dart';
import 'package:vdl/features/download/hls_downloader.dart';

void main() {
  test('服务器忽略 Range 时安全回退单连接', () async {
    final payload = Uint8List.fromList(
      List<int>.generate(20 * 1024 * 1024, (i) => i & 0xff),
    );
    final server = await HttpServer.bind(InternetAddress.loopbackIPv4, 0);
    server.listen((request) async {
      final range = request.headers.value('range');
      final response = request.response;
      if (range == 'bytes=0-0') {
        response.statusCode = HttpStatus.partialContent;
        response.headers.set('content-range', 'bytes 0-0/${payload.length}');
        response.headers.contentLength = 1;
        response.add(payload.sublist(0, 1));
      } else {
        response.statusCode = HttpStatus.ok;
        response.headers.contentLength = payload.length;
        response.add(payload);
      }
      await response.close();
    });

    final dir = await Directory.systemTemp.createTemp('_tmp_vdl_download_');
    final target = File('${dir.path}${Platform.pathSeparator}clip.bin');
    try {
      await const Downloader().download(
        url: 'http://${server.address.address}:${server.port}/clip.bin',
        target: target,
        connections: 2,
        onProgress: (_) {},
      );
      expect(await target.readAsBytes(), payload);
    } finally {
      await server.close(force: true);
      await dir.delete(recursive: true);
    }
  });

  test('HLS 混合 METHOD=NONE 和加密 KEY 时仍判定为加密', () {
    expect(
      HlsDownloader.playlistIsEncrypted(
        '#EXTM3U\n#EXT-X-KEY:METHOD=NONE\n'
        '#EXT-X-KEY:METHOD=AES-128,URI="key.bin"\n',
      ),
      isTrue,
    );
    expect(
      HlsDownloader.playlistIsEncrypted(
        '#EXTM3U\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:1,\na.ts\n',
      ),
      isFalse,
    );
  });
}
