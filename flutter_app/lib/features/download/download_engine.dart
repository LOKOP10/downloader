import 'dart:async';
import 'dart:io';

import 'package:vdl/shared/net/http.dart';

/// 取消令牌：任务页点「取消」时置位，正在跑的连接会尽快退出。
class CancelToken {
  bool _cancelled = false;

  bool get isCancelled => _cancelled;

  void cancel() => _cancelled = true;

  void throwIfCancelled() {
    if (_cancelled) throw const DownloadCancelled();
  }
}

class DownloadCancelled implements Exception {
  const DownloadCancelled();

  @override
  String toString() => '已取消';
}

/// 下载进度快照。
class DownloadProgress {
  const DownloadProgress({
    required this.received,
    required this.total,
    required this.speed,
  });

  final int received;
  final int total;
  final double speed;

  double get ratio =>
      total <= 0 ? 0 : (received / total).clamp(0, 1).toDouble();

  String get receivedText => sizeText(received);

  String get totalText => total <= 0 ? '未知' : sizeText(total);

  String get speedText => sizeText(speed.round()) + '/s';

  static String sizeText(int bytes) {
    if (bytes < 1024) return '${bytes} B';
    if (bytes < 1024 * 1024) return '${(bytes / 1024).toStringAsFixed(1)} KB';
    if (bytes < 1024 * 1024 * 1024) {
      return '${(bytes / 1024 / 1024).toStringAsFixed(1)} MB';
    }
    return '${(bytes / 1024 / 1024 / 1024).toStringAsFixed(2)} GB';
  }
}

/// 多连接分段下载器。
///
/// 先探测服务器是否支持 Range：支持就切 N 段并发写同一文件的不同偏移，
/// 不支持则退回单连接顺序写。CDN（抖音 / B站）基本都支持 206。
class Downloader {
  const Downloader();

  /// 小于 2MB 的文件单独切段没意义，直接单连接。
  static const _chunkThreshold = 2 * 1024 * 1024;

  /// 每段至少这么大：段太碎时每个请求的建连开销（TCP+TLS 约 200ms）占比变高，
  /// 反而更慢，也更容易被 CDN 判定为异常流量。
  static const _minChunk = 8 * 1024 * 1024;

  /// 段数规划：并发上限 16，且按文件大小兜住最少段大小。
  static int planParts(int total, int connections) {
    final wanted = connections.clamp(1, 16);
    if (total < _chunkThreshold) return 1;
    final affordable = total ~/ _minChunk;
    if (affordable <= 0) return 1;
    return wanted < affordable ? wanted : affordable;
  }

  Future<void> download({
    required String url,
    required File target,
    int connections = 4,
    Map<String, String>? headers,
    required void Function(DownloadProgress) onProgress,
    CancelToken? cancelToken,
  }) async {
    // 整个下载共用一个 HttpClient：探针、各分段、失败重试都走它的连接池，
    // 不再每次请求都重新做 TLS 握手 —— 手机上实测单次握手 10~16 秒，
    // 每段各来一次等于白等十几秒。
    final client = AppHttp.newClient();
    client.maxConnectionsPerHost = connections.clamp(1, 16) + 2;
    try {
      final probe = await _probeTotal(url, headers, client);
      final total = probe.total;
      var parts = probe.supportsRanges ? planParts(total, connections) : 1;
      await target.parent.create(recursive: true);

      // 多段并发先按分段结果写；如果服务器实际忽略了 Range，重新用单连接覆盖目标文件。
      for (var attempt = 0; attempt < 2; attempt++) {
        final file = await target.open(mode: FileMode.write);
        if (total > 0) await file.truncate(total);
        var writeLock = Future<void>.value();
        Future<void> writeAt(int position, List<int> chunk) {
          final task = writeLock.then((_) async {
            await file.setPosition(position);
            await file.writeFrom(chunk);
          });
          writeLock = task.catchError((Object _) {});
          return task;
        }

        var received = 0;
        var lastBytes = 0;
        var lastAt = DateTime.now();
        var smoothSpeed = 0.0;
        void report() {
          final now = DateTime.now();
          final ms = now.difference(lastAt).inMilliseconds;
          if (ms >= 300) {
            final instant = (received - lastBytes) * 1000 / ms;
            smoothSpeed = smoothSpeed <= 0
                ? instant
                : smoothSpeed * 0.65 + instant * 0.35;
            lastBytes = received;
            lastAt = now;
          }
          onProgress(
            DownloadProgress(
              received: received,
              total: total > 0 ? total : received,
              speed: smoothSpeed,
            ),
          );
        }

        try {
          if (parts <= 1) {
            await _fetchRange(
              url: url,
              headers: headers,
              writeAt: writeAt,
              start: 0,
              end: total > 0 ? total - 1 : null,
              expectedTotal: total > 0 ? total : null,
              allowFullResponse: true,
              onBytes: (n) {
                received += n;
                report();
              },
              cancelToken: cancelToken,
              client: client,
            );
          } else {
            final chunk = (total / parts).ceil();
            var offset = 0;
            final futures = <Future<void>>[];
            for (var i = 0; i < parts; i++) {
              final start = offset;
              final end = (start + chunk - 1).clamp(0, total - 1);
              offset = end + 1;
              if (start > end) break;
              futures.add(
                _fetchRange(
                  url: url,
                  headers: headers,
                  writeAt: writeAt,
                  start: start,
                  end: end,
                  expectedTotal: total,
                  allowFullResponse: false,
                  onBytes: (n) {
                    received += n;
                    report();
                  },
                  cancelToken: cancelToken,
                  client: client,
                ),
              );
            }
            try {
              await Future.wait(futures);
            } on _RangeUnsupported {
              if (attempt == 1) rethrow;
              parts = 1;
              continue;
            }
          }
          report();
          return;
        } finally {
          await file.close();
        }
      }
    } finally {
      // 连接池交给 HttpClient 回收；这里只释放资源（重试/后续请求已在同一个池里）
      client.close();
    }
  }

  Future<_ProbeResult> _probeTotal(
    String url,
    Map<String, String>? headers,
    HttpClient client,
  ) async {
    final req = await client.getUrl(Uri.parse(url));
    (headers ?? AppHttp.headers()).forEach(req.headers.set);
    req.headers.set('Range', 'bytes=0-0');
    final resp = await req.close();
    await resp.drain<void>();
    if (resp.statusCode == 206) {
      final range = _parseContentRange(resp.headers.value('content-range'));
      if (range != null && range.total > 0) {
        return _ProbeResult(range.total, true);
      }
      return const _ProbeResult(0, false);
    }
    if (resp.statusCode >= 400) {
      throw HttpException(
        '下载探测失败 HTTP ${resp.statusCode}',
        uri: Uri.parse(url),
      );
    }
    final len = resp.contentLength;
    return _ProbeResult(len > 0 ? len : 0, false);
  }

  Future<void> _fetchRange({
    required String url,
    required Map<String, String>? headers,
    required Future<void> Function(int position, List<int> chunk) writeAt,
    required int start,
    required int? end,
    required int? expectedTotal,
    required bool allowFullResponse,
    required void Function(int) onBytes,
    CancelToken? cancelToken,
    required HttpClient client,
  }) async {
    // 不再自建 client：连接由 download() 的共享池提供（keep-alive 复用，
    // 避免每段重做一次 TLS 握手）。
    final req = await client.getUrl(Uri.parse(url));
    (headers ?? AppHttp.headers()).forEach(req.headers.set);
    if (end != null) req.headers.set('Range', 'bytes=${start}-${end}');
    final resp = await req.close().timeout(const Duration(seconds: 30));
    if (resp.statusCode >= 400) {
      throw HttpException('下载失败 HTTP ${resp.statusCode}');
    }
    int? expectedLength;
    if (resp.statusCode == 206) {
      final range = _parseContentRange(resp.headers.value('content-range'));
      if (range == null ||
          range.start != start ||
          (end != null && range.end != end) ||
          (expectedTotal != null && range.total != expectedTotal)) {
        throw HttpException('服务器返回了无效的 Content-Range', uri: Uri.parse(url));
      }
      expectedLength = range.end - range.start + 1;
    } else if (resp.statusCode == 200) {
      if (!allowFullResponse || start != 0) {
        throw const _RangeUnsupported();
      }
      if (expectedTotal != null) {
        if (resp.contentLength >= 0 && resp.contentLength != expectedTotal) {
          throw HttpException('响应长度与探测总长度不一致', uri: Uri.parse(url));
        }
        expectedLength = expectedTotal;
      } else if (resp.contentLength >= 0) {
        expectedLength = resp.contentLength;
      }
    } else {
      throw HttpException(
        '下载返回了意外的 HTTP ${resp.statusCode}',
        uri: Uri.parse(url),
      );
    }
    if (expectedLength != null &&
        resp.contentLength >= 0 &&
        resp.contentLength != expectedLength) {
      throw HttpException('响应长度与请求区间不一致', uri: Uri.parse(url));
    }
    var position = start;
    var receivedInRange = 0;
    await for (final chunk in resp) {
      cancelToken?.throwIfCancelled();
      if (end != null && position + chunk.length > end + 1) {
        throw HttpException('服务器返回内容超出请求区间', uri: Uri.parse(url));
      }
      await writeAt(position, chunk);
      position += chunk.length;
      receivedInRange += chunk.length;
      onBytes(chunk.length);
    }
    if (expectedLength != null && receivedInRange != expectedLength) {
      throw HttpException(
        '下载内容提前结束（$receivedInRange/$expectedLength）',
        uri: Uri.parse(url),
      );
    }
    if (expectedLength == null &&
        resp.contentLength >= 0 &&
        receivedInRange != resp.contentLength) {
      throw HttpException('下载内容长度不完整', uri: Uri.parse(url));
    }
  }
}

class _ProbeResult {
  const _ProbeResult(this.total, this.supportsRanges);

  final int total;
  final bool supportsRanges;
}

class _RangeUnsupported implements Exception {
  const _RangeUnsupported();
}

class _ContentRange {
  const _ContentRange(this.start, this.end, this.total);

  final int start;
  final int end;
  final int total;
}

_ContentRange? _parseContentRange(String? value) {
  if (value == null) return null;
  final match = RegExp(
    r'^\s*bytes\s+(\d+)-(\d+)/(\d+)\s*$',
    caseSensitive: false,
  ).firstMatch(value);
  if (match == null) return null;
  final start = int.tryParse(match.group(1)!);
  final end = int.tryParse(match.group(2)!);
  final total = int.tryParse(match.group(3)!);
  if (start == null || end == null || total == null || end < start) {
    return null;
  }
  return _ContentRange(start, end, total);
}
