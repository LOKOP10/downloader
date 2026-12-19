import 'package:flutter_test/flutter_test.dart';
import 'package:vdl/features/manga/data/jm_client.dart';
import 'package:vdl/shared/net/http.dart';
import 'package:vdl/shared/site.dart';

void main() {
  setUp(() => AppHttp.cookies.clear());

  group('平台 Cookie 域名边界', () {
    test('只允许平台自有域名', () {
      expect(
        AppHttp.allowsPlatformCookie(
          SitePlatform.x,
          'https://x.com/user/status/1',
        ),
        isTrue,
      );
      expect(
        AppHttp.allowsPlatformCookie(
          SitePlatform.xhs,
          'https://www.xiaohongshu.com/explore/65a1b2c3d4e5f60708090a1b',
        ),
        isTrue,
      );
      expect(
        AppHttp.allowsPlatformCookie(
          SitePlatform.bili,
          'https://www.bilibili.com/video/BV1xx411c7mD',
        ),
        isTrue,
      );
      expect(
        AppHttp.allowsPlatformCookie(
          SitePlatform.x,
          'https://evil.example/x.com',
        ),
        isFalse,
      );
      expect(
        AppHttp.allowsPlatformCookie(
          SitePlatform.xhs,
          'https://a.evilxiaohongshu.com/explore/1',
        ),
        isFalse,
      );
      expect(
        AppHttp.allowsPlatformCookie(
          SitePlatform.bili,
          'https://evilbilibili.com/video/1',
        ),
        isFalse,
      );
      expect(
        AppHttp.allowsPlatformCookie(
          SitePlatform.douyin,
          'https://v.douyin.com/abc/',
        ),
        isTrue,
      );
    });

    test('平台 Cookie 不会附加到第三方主机', () {
      AppHttp.cookies[SitePlatform.x] = 'auth_token=secret';
      final trusted = AppHttp.headers(
        platform: SitePlatform.x,
        url: 'https://x.com/user/status/1',
      );
      final untrusted = AppHttp.headers(
        platform: SitePlatform.x,
        url: 'https://evil.example/user/status/1',
      );
      expect(trusted['Cookie'], 'auth_token=secret');
      expect(untrusted.containsKey('Cookie'), isFalse);
    });
  });

  group('JmClient 域名边界', () {
    test('拒绝只有相同后缀的伪造域名', () {
      expect(JmClient.instance.isJmHost('www.cdngwc.net'), isTrue);
      expect(JmClient.instance.isJmHost('cdn-msp.jmapiproxy1.cc'), isTrue);
      expect(JmClient.instance.isJmHost('evilcdngwc.net'), isFalse);
      expect(
        JmClient.instance.isJmHost('cdn-msp.jmapiproxy1.cc.evil.com'),
        isFalse,
      );
    });
  });
}
