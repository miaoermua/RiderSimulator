import 'dart:async';

import 'package:flutter/material.dart';

import 'alert_center.dart';
import 'game_client.dart';
import 'game_state.dart';
import 'location_service.dart';
import 'screens/login_page.dart';
import 'screens/rider_home.dart';
import 'widgets/app_toast.dart';

void main() {
  WidgetsFlutterBinding.ensureInitialized();
  runApp(const RiderApp());
}

/// 应用根：先登录，进主界面后保持同一条连接。
class RiderApp extends StatefulWidget {
  const RiderApp({super.key});

  @override
  State<RiderApp> createState() => _RiderAppState();
}

class _RiderAppState extends State<RiderApp> {
  final GameState _state = GameState();
  GameClient? _client;

  @override
  void initState() {
    super.initState();
    // 状态层只发事件，弹通知 / 播音效在这里接上。
    _state.onAlert = AlertCenter.instance.show;
    // 通知插件要等 Flutter 引擎起来才可用，所以放在 runApp 之后，
    // 而且不 await：权限弹窗不该挡首帧。
    unawaited(AlertCenter.instance.init());
    // 定位频率是本地偏好，跟账号无关，先读出来再决定要不要开流。
    LocationService.instance.loadSaved();
    // 「平台偏好」也是本地开关，同样与账号无关。不 await：
    // 读盘失败最多是首帧按默认（关）渲染，不该拖慢启动。
    unawaited(_state.loadPlatformPref());
    unawaited(_state.loadNavApp());
  }

  /// 已经发起了连接（等着握手结果）。
  bool _entered = false;

  /// 握手成功。**只有到这一步才放进主界面**——名字 / 密码不对时服务端会拒绝，
  /// 那时得把人留在登录页上看到原因，而不是丢进一个没有数据的骑手首页。
  bool _welcomed = false;

  /// 上一次登录被拒的原因。
  String? _loginError;

  void _enter(LoginRequest req) {
    final client = _client ??= GameClient(_state);

    client.onWelcome = () {
      if (!mounted) return;
      setState(() => _welcomed = true);
    };
    client.onAuthError = (reason) {
      if (!mounted) return;
      // toast 立刻弹一次：登录页的红色横幅要等重绘、还要在滚动区里找，
      // 而骑手点完「进入」那一刻眼睛还在按钮附近。两条并存，不互相替代。
      showAppToast('登录失败：$reason', bad: true);
      // 退回登录页，并把服务端给的原因留在那儿。
      setState(() {
        _entered = false;
        _welcomed = false;
        _loginError = reason;
      });
    };
    // 超时只在每次中断时报一次（GameClient 内部已去重），
    // 所以这里不用再判断——重连期间的循环不会刷屏。
    client.onConnectTimeout = (why) {
      if (!mounted) return;
      showAppToast(why, bad: true);
    };

    client.connect(
      req.url,
      token: req.token,
      riderName: req.riderName,
      password: req.password,
    );
    setState(() {
      _entered = true;
      _welcomed = false;
      _loginError = null;
    });
  }

  @override
  void dispose() {
    _client?.dispose();
    _state.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return MaterialApp(
      title: '骑手模拟器',
      debugShowCheckedModeBanner: false,
      theme: ThemeData(
        colorScheme: ColorScheme.fromSeed(seedColor: const Color(0xFF1976D2)),
        useMaterial3: true,
      ),
      // 暗色主题：同一个种子色，`brightness: dark` 让 Material 3 自己
      // 摊出整套暗色表面阶梯（surface / surfaceContainer / outline…），
      // 不手写第二套颜色。
      //
      // `themeMode: system` = 跟随系统设置。骑手在夜里跑单，系统切到深色
      // 时这里不该还是一块白屏；反过来白天也不该强制暗下去。
      darkTheme: ThemeData(
        colorScheme: ColorScheme.fromSeed(
          seedColor: const Color(0xFF1976D2),
          brightness: Brightness.dark,
        ),
        useMaterial3: true,
      ),
      themeMode: ThemeMode.system,
      home: (_entered && _welcomed)
          ? RiderHomePage(state: _state, client: _client!)
          : LoginPage(onEnter: _enter, error: _loginError),
    );
  }
}
