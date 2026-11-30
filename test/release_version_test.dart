import 'dart:io';

import 'package:flutter_test/flutter_test.dart';

String _read(String path) => File(path).readAsStringSync();

void main() {
  test('1.2.3 release metadata is synchronized across build systems', () {
    final pubspec = _read('pubspec.yaml');
    final runner = _read('windows/runner/Runner.rc');
    final installer = _read('installer.iss');

    expect(pubspec, contains('version: 1.2.3+9'));
    expect(runner, contains('#define VERSION_AS_NUMBER 1,2,3,9'));
    expect(runner, contains('#define VERSION_AS_STRING "1.2.3"'));
    expect(installer, contains('#define AppVersion "1.2.3"'));
    expect(installer, contains('VersionInfoVersion=1.2.3.9'));
  });

  test('macOS entitlements permit update downloads', () {
    const key = '<key>com.apple.security.files.downloads.read-write</key>';
    expect(_read('macos/Runner/DebugProfile.entitlements'), contains(key));
    expect(_read('macos/Runner/Release.entitlements'), contains(key));
  });
}
