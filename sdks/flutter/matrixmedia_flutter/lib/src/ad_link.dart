/// The link of an ad, ready to open, or null when it must not be opened.
///
/// The link is typed in by the advertiser. Only absolute `https` links
/// with a host are opened: some other schemes can run code in the page.
String? safeAdLink(String? link) {
  if (link == null) return null;
  final uri = Uri.tryParse(link.trim());
  if (uri == null || uri.host.isEmpty) return null;
  // `scheme` is lower case after parsing.
  if (uri.scheme != 'https') return null;
  return uri.toString();
}
