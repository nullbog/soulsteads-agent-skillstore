"""Read-only Skills over MCP projection of reviewed Skillstore packages."""

import base64
import json
import mimetypes
import re
from posixpath import splitext
from urllib.parse import quote

import yaml

from . import package as pkg
from .errors import NotFound, UsageError


EXTENSION = 'io.modelcontextprotocol/skills'
METHODS = {'skills/list', 'skills/get', 'resources/list', 'resources/templates/list', 'resources/read'}
PREFIX = 'skill://versions/'
PAGE_SIZE = 8
RESOURCE_RELEASES_PER_PAGE = 4
MAX_ENTRY_BYTES = 256 * 1024
MAX_SKILL_BYTES = 16 * 1024 * 1024
_PORTABLE_MIME_TYPES = {'.aac': 'audio/aac', '.srt': 'text/plain'}


class _CoreFrontmatterLoader(yaml.SafeLoader):
    # Keep PyYAML's safe constructors, but not its YAML 1.1 implicit types.
    # Isolate this schema from the registry's legacy package validation.
    yaml_implicit_resolvers = {}

    def construct_yaml_int(self, node):
        value = self.construct_scalar(node)
        if value.startswith(('0o', '0x')):
            return int(value, 0)
        return int(value, 10)


# YAML 1.2.2 core schema, §10.3.2. Register ints before floats: the
# decimal regexes overlap. Unmatched plain scalars remain strings.
for _tag, _pattern, _initials in (
    ('null', r'(?:null|Null|NULL|~|)\Z', ['', '~', 'n', 'N']),
    ('bool', r'(?:true|True|TRUE|false|False|FALSE)\Z', 'tTfF'),
    ('int', r'(?:[-+]?[0-9]+|0o[0-7]+|0x[0-9a-fA-F]+)\Z', '-+0123456789'),
    ('float', r'(?:[-+]?(?:\.[0-9]+|[0-9]+(?:\.[0-9]*)?)(?:[eE][-+]?[0-9]+)?'
     r'|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))\Z', '-+.0123456789'),
):
    _CoreFrontmatterLoader.add_implicit_resolver('tag:yaml.org,2002:' + _tag, re.compile(_pattern), _initials)
_CoreFrontmatterLoader.add_constructor('tag:yaml.org,2002:int', _CoreFrontmatterLoader.construct_yaml_int)


def _name_is_valid(name):
    return isinstance(name, str) and len(name) <= pkg.MAX_NAME and pkg.NAME_RE.fullmatch(name) is not None


def _json_keys(value):
    if isinstance(value, dict):
        return all(isinstance(key, str) and _json_keys(item) for key, item in value.items())
    if isinstance(value, list):
        return all(_json_keys(item) for item in value)
    return True


def _load(store, name, version):
    release = store.release(name, version)
    if release['status'] != 'reviewed':
        raise NotFound('reviewed MCP skill not found')
    # Package admission already verifies the tree against the registry digest.
    files = pkg.unpack(store.package(name, version))
    pkg.verify_digest(files, release['digest'], 'reviewed MCP skill')
    current = store.release(name, version)
    if current['status'] != 'reviewed' or current['digest'] != release['digest']:
        raise NotFound('reviewed MCP skill not found')

    index = pkg.manifest(files)
    if sum(item['size'] for item in index.values()) > MAX_SKILL_BYTES:
        raise NotFound('reviewed package exceeds the MCP skill size limit')
    try:
        frontmatter, _ = pkg.parse_frontmatter(files['SKILL.md'][0], loader=_CoreFrontmatterLoader)
    except ValueError:
        raise NotFound('reviewed package does not have a supported MCP skill manifest') from None
    if frontmatter.get('name') != name or not isinstance(frontmatter.get('description'), str):
        raise NotFound('reviewed MCP skill not found')
    root = f'{PREFIX}{version}/{name}/'
    uris = {root + quote(path, safe='/'): path for path in index}
    entry = {
        'uri': root + 'SKILL.md',
        'frontmatter': frontmatter,
        'resources': [
            {'uri': uri, 'digest': 'sha256:' + index[path]['sha256'], 'size': index[path]['size']}
            for uri, path in uris.items()
        ],
    }
    try:
        if not _json_keys(frontmatter) or len(json.dumps(entry, allow_nan=False)) > MAX_ENTRY_BYTES:
            raise ValueError('not a bounded JSON object')
    except (ValueError, TypeError, RecursionError):
        raise NotFound('reviewed package does not have a supported MCP skill manifest') from None
    return entry, files, uris


def _page(store, params):
    after = params.get('cursor')
    if after is not None and not _name_is_valid(after):
        raise UsageError('invalid page cursor')
    rows = [row for row in store.list_skills() if after is None or row['name'] > after]
    entries = []
    for row in rows[:PAGE_SIZE]:
        try:
            entry, _, _ = _load(store, row['name'], row['latest_reviewed'])
        except NotFound:
            continue  # A withdrawal or ineligible package can leave a partial page.
        entries.append(entry)
    return entries, {'nextCursor': rows[PAGE_SIZE - 1]['name']} if len(rows) > PAGE_SIZE else {}


def _mime_type(path):
    if path.lower().endswith('.md'):
        return 'text/markdown'
    stem, extension = splitext(path)
    if extension in ('.gz', '.bz2', '.xz', '.br', '.Z'):
        _, extension = splitext(stem)
    portable_type = _PORTABLE_MIME_TYPES.get(extension.lower())
    if portable_type is not None:
        return portable_type
    return mimetypes.guess_type(path)[0] or 'application/octet-stream'


def _resource_page(store, params):
    after = None
    cursor = params.get('cursor')
    if cursor is not None:
        if not isinstance(cursor, str):
            raise UsageError('invalid resource cursor')
        name, _, version = cursor.partition('@')
        if not _name_is_valid(name) or not _recorded_version_is_valid(version):
            raise UsageError('invalid resource cursor')
        after = (name, version)
    releases = sorted(
        (row['name'], release['version'])
        for row in store.list_skills()
        for release in row['versions']
        if release['status'] == 'reviewed'
        and (after is None or (row['name'], release['version']) > after)
    )
    resources = []
    page = releases[:RESOURCE_RELEASES_PER_PAGE]
    for name, version in page:
        try:
            entry, _, uris = _load(store, name, version)
        except NotFound:
            continue  # A release can be withdrawn or ineligible between reads.
        for uri, path in uris.items():
            resource = {'uri': uri, 'name': path, 'mimeType': _mime_type(path)}
            if uri == entry['uri']:
                resource.update(name=name, description=entry['frontmatter']['description'])
            resources.append(resource)
    result = {'resources': resources}
    if len(releases) > len(page):
        result['nextCursor'] = '@'.join(page[-1])
    return result


def _recorded_version_is_valid(version):
    # Reads use historical spelling; only publication requires ASCII versions.
    try:
        pkg.parse_version(version, recorded=True)
    except (UsageError, ValueError):
        return False
    return True


def _parse_uri(uri):
    if isinstance(uri, str) and uri.startswith(PREFIX):
        parts = uri[len(PREFIX):].split('/', 2)
        if len(parts) == 3 and _name_is_valid(parts[1]) and _recorded_version_is_valid(parts[0]):
            return parts[:2]
    raise NotFound('reviewed MCP skill resource not found')


def call(store, method, params):
    if method == 'resources/templates/list':
        return {'resourceTemplates': []}
    if method == 'skills/list':
        entries, pagination = _page(store, params)
        return {'skills': entries, **pagination}
    if method == 'resources/list':
        return _resource_page(store, params)

    uri = params.get('uri')
    version, name = _parse_uri(uri)
    if method == 'skills/get' and uri != f'{PREFIX}{version}/{name}/SKILL.md':
        raise NotFound('reviewed MCP skill not found')
    entry, files, uris = _load(store, name, version)
    if method == 'skills/get':
        return {'skill': entry}
    # Caller URIs select only exact keys in the verified manifest, never a local path.
    path = uris.get(uri)
    if path is None:
        raise NotFound('reviewed MCP skill resource not found')
    content = files[path][0]
    mime = _mime_type(path)
    result = {'uri': uri, 'mimeType': mime}
    if mime.startswith('text/') or mime in ('application/json', 'application/yaml'):
        try:
            result['text'] = content.decode('utf-8')
        except UnicodeDecodeError:
            pass
    if 'text' not in result:
        result['blob'] = base64.b64encode(content).decode('ascii')
    return {'contents': [result]}
