import 'dart:async';

import 'package:flutter_markdown_plus/flutter_markdown_plus.dart';
import 'package:material_ui/material_ui.dart';
import 'package:url_launcher/url_launcher.dart';

bool isAllowedUpdateMarkdownLink(Uri uri) =>
    (uri.scheme == 'http' || uri.scheme == 'https') &&
    uri.host.isNotEmpty &&
    uri.userInfo.isEmpty;

Future<bool> _openUpdateMarkdownLink(Uri uri) =>
    launchUrl(uri, mode: LaunchMode.externalApplication);

class UpdateNotesMarkdown extends StatelessWidget {
  const UpdateNotesMarkdown({super.key, required this.data, this.openLink});

  final String data;
  final Future<bool> Function(Uri uri)? openLink;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final muted = theme.colorScheme.onSurfaceVariant;
    return MarkdownBody(
      key: const Key('update-notes-markdown'),
      data: data,
      selectable: true,
      fitContent: true,
      styleSheet: MarkdownStyleSheet(
        p: theme.textTheme.bodyMedium,
        pPadding: const EdgeInsets.only(bottom: 6),
        a: theme.textTheme.bodyMedium?.copyWith(
          color: theme.colorScheme.primary,
          decoration: TextDecoration.underline,
        ),
        strong: theme.textTheme.bodyMedium?.copyWith(
          fontWeight: FontWeight.w700,
        ),
        em: theme.textTheme.bodyMedium?.copyWith(fontStyle: FontStyle.italic),
        h1: theme.textTheme.titleLarge?.copyWith(fontWeight: FontWeight.w700),
        h2: theme.textTheme.titleMedium?.copyWith(fontWeight: FontWeight.w700),
        h3: theme.textTheme.titleSmall?.copyWith(fontWeight: FontWeight.w700),
        h4: theme.textTheme.titleSmall?.copyWith(fontWeight: FontWeight.w600),
        h5: theme.textTheme.bodyLarge?.copyWith(fontWeight: FontWeight.w600),
        h6: theme.textTheme.bodyMedium?.copyWith(fontWeight: FontWeight.w600),
        blockSpacing: 8,
        listIndent: 20,
        blockquote: theme.textTheme.bodyMedium?.copyWith(color: muted),
        blockquotePadding: const EdgeInsets.fromLTRB(10, 6, 10, 6),
        blockquoteDecoration: BoxDecoration(
          color: theme.colorScheme.surfaceContainerHighest,
          border: Border(
            left: BorderSide(color: theme.colorScheme.primary, width: 3),
          ),
        ),
        code: theme.textTheme.bodySmall?.copyWith(
          fontFamily: 'monospace',
          backgroundColor: theme.colorScheme.surfaceContainerHighest,
        ),
        codeblockPadding: const EdgeInsets.all(10),
        codeblockDecoration: BoxDecoration(
          color: theme.colorScheme.surfaceContainerHighest,
          borderRadius: BorderRadius.circular(8),
        ),
        tableBorder: TableBorder.all(color: theme.colorScheme.outlineVariant),
        tableCellsPadding: const EdgeInsets.all(6),
      ),
      onTapLink: (_, href, _) {
        if (href == null) return;
        final uri = Uri.tryParse(href);
        if (uri == null || !isAllowedUpdateMarkdownLink(uri)) return;
        unawaited((openLink ?? _openUpdateMarkdownLink)(uri));
      },
      imageBuilder: (_, _, alt) =>
          alt == null || alt.isEmpty ? const SizedBox.shrink() : Text(alt),
    );
  }
}
