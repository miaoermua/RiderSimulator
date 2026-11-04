import 'package:flutter/material.dart';

import '../game_client.dart';
import '../protocol.dart';

/// 报备抽屉。
///
/// 一个入口、两种诉求：
///
/// - **取消订单**：不干了。走的仍是 `reject`——已经接下的单取消要罚款，
///   罚多少由服务端 `fine.cancel_cents` 定，这里不重复解释，只让人确认一次；
/// - **商家出餐慢**：报备之后**不会立刻加时**。服务端只在订单上挂个记，
///   等真正出餐那一刻按「实际等了多少分钟 × 平台配的倍率」补承诺时限，
///   再推一条 `order_extended` 告诉骑手补了多少。
///
/// 为什么不在报备当下就加时：那样人人都学会「到店先点一下」，报备从申诉
/// 变成白嫖时限。等出餐才结算，报的就必须是真的等过。
Future<void> showReportSheet(
  BuildContext context, {
  required OrderView order,
  required GameClient client,
}) {
  return showModalBottomSheet<void>(
    context: context,
    showDragHandle: true,
    builder: (_) => _ReportSheet(order: order, client: client),
  );
}

class _ReportSheet extends StatelessWidget {
  const _ReportSheet({required this.order, required this.client});

  final OrderView order;
  final GameClient client;

  Future<void> _cancel(BuildContext context) async {
    final ok = await showDialog<bool>(
      context: context,
      builder: (dialogCtx) => AlertDialog(
        title: const Text('取消订单？'),
        content: Text(
          '「${order.merchantName}」这单取消后要按平台规则扣钱，且不能反悔。',
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.of(dialogCtx).pop(false),
            child: const Text('再想想'),
          ),
          FilledButton(
            onPressed: () => Navigator.of(dialogCtx).pop(true),
            child: const Text('取消订单'),
          ),
        ],
      ),
    );
    if (ok != true) return;
    client.reject(order.id);
    if (context.mounted) Navigator.of(context).pop();
  }

  @override
  Widget build(BuildContext context) {
    final scheme = Theme.of(context).colorScheme;
    return SafeArea(
      child: Column(
        mainAxisSize: MainAxisSize.min,
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Padding(
            padding: const EdgeInsets.fromLTRB(16, 4, 16, 8),
            child: Text(
              '报备 · ${order.merchantName}',
              style: Theme.of(context)
                  .textTheme
                  .titleMedium
                  ?.copyWith(fontWeight: FontWeight.bold),
            ),
          ),
          ListTile(
            leading: Icon(Icons.cancel_outlined, color: scheme.error),
            title: const Text('取消订单'),
            subtitle: const Text('不再配送这一单，按平台规则扣钱'),
            onTap: () => _cancel(context),
          ),
          const Divider(height: 1),
          ListTile(
            leading: const Icon(Icons.hourglass_bottom),
            title: const Text('商家出餐慢'),
            subtitle: const Text('已到店等餐时上报；出餐后按实际等待时长补承诺时限'),
            onTap: () {
              client.reportSlow(order.id);
              Navigator.of(context).pop();
              ScaffoldMessenger.of(context).showSnackBar(
                const SnackBar(
                  content: Text('已报备「商家出餐慢」，出餐时会按等待时长补时限'),
                  duration: Duration(seconds: 3),
                ),
              );
            },
          ),
          const SizedBox(height: 8),
        ],
      ),
    );
  }
}
