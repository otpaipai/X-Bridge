#!/usr/bin/python3 -I
"""Inspect AD remote logon rights for the packaged PAM services (Python 3.6+)."""
import argparse
import configparser
import fcntl
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile


ROOT = Path('/etc/sssd')
REMOTE = 'ad_gpo_map_remote_interactive'
SERVICES = ('xbridge', 'xbridge-session')
DOMAIN = re.compile(r'[A-Za-z0-9_][A-Za-z0-9_.-]{0,199}')


class PolicyError(Exception):
    pass


def check_owner(path, directory=False):
    st = path.lstat()
    expected = stat.S_ISDIR if directory else stat.S_ISREG
    if (not expected(st.st_mode) or st.st_uid != os.geteuid() or
            st.st_mode & (0o022 if directory else 0o077)):
        raise PolicyError('Check ownership, permissions or symlink at {}'.format(path))


def read_domains(root):
    """Read only the relevant, unambiguous subset. Never print SSSD file contents."""
    check_owner(root, directory=True)
    snippets = root / 'conf.d'
    paths = [root / 'sssd.conf'] if os.path.lexists(str(root / 'sssd.conf')) else []
    if os.path.lexists(str(snippets)):
        check_owner(snippets, directory=True)
        paths += sorted(p for p in snippets.glob('*.conf') if not p.name.startswith('.'))
    settings = {}
    for path in paths:
        check_owner(path)
        ini = configparser.RawConfigParser(delimiters=('=',), empty_lines_in_values=False)
        try:
            with path.open(encoding='utf-8') as f:
                # SSSD accepts indented keys. Do not let ConfigParser interpret
                # one as a continuation of the previous (possibly unrelated) key.
                ini.read_file((line.lstrip() for line in f), source=str(path))
        except (configparser.Error, UnicodeError):
            raise PolicyError('Cannot safely parse {}. Run sssctl config-check.'.format(path))
        if ini.defaults():
            raise PolicyError('Unexpected DEFAULT section in {}'.format(path))
        for section in ini.sections():
            if section.strip() != section:
                raise PolicyError('Unexpected whitespace in a section name. Review sssd.conf.')
            if section != 'sssd' and not section.lower().startswith('domain/'):
                continue
            values = settings.setdefault(section, {})
            for key, value in ini.items(section):
                if key not in ('domains', 'enabled', 'id_provider', 'access_provider',
                               'ad_gpo_access_control', 'ad_gpo_default_right') and not key.startswith('ad_gpo_map_'):
                    continue
                # Do not guess precedence between snippets or hide a site's overrides.
                if '\n' in value or (key in values and values[key] != value):
                    raise PolicyError('Ambiguous {} in [{}]. Review the SSSD snippets.'.format(key, section))
                values[key] = value
    names = settings.pop('sssd', {}).get('domains', '')
    active = {name.strip().lower() for name in names.split(',')}
    domains = {}
    for section, values in settings.items():
        name = section[7:]
        if '/' in name:  # Trusted subdomain, not a top-level provider.
            continue
        if not section.startswith('domain/') or not DOMAIN.fullmatch(name):
            raise PolicyError('Review nonstandard SSSD domain section names manually.')
        enabled = values.get('enabled', str(name.lower() in active)).lower()
        if enabled not in ('true', 'false'):
            raise PolicyError('Ambiguous enabled flag. Review sssd.conf.')
        if enabled == 'true':
            if name.lower() in (d.lower() for d in domains):
                raise PolicyError('Ambiguous domain names. Review sssd.conf.')
            domains[name] = values
    return domains


def plan(name, values):
    """Only add unclassified services subject to the AD default deny rule."""
    if values.get('id_provider', '').lower() != 'ad' or values.get('access_provider', '').lower() != 'ad':
        if values.get('access_provider', '').lower() == 'simple':
            raise PolicyError('The simple access provider is active. Check the allowed and denied users and groups.')
        raise PolicyError('AD GPO access control does not apply. Check access_provider and account restrictions.')
    if values.get('ad_gpo_access_control', 'enforcing').lower() != 'enforcing':
        raise PolicyError('AD GPO enforcement is not enabled. Check the actual access policy.')
    mapped = set()
    for key, value in values.items():
        if not key.startswith('ad_gpo_map_'):
            continue
        for entry in value.split(','):
            entry = entry.strip().lower()
            if entry.lstrip('+-').strip() not in SERVICES:
                continue
            if key != REMOTE or not entry.startswith('+') or entry[1:] not in SERVICES:
                raise PolicyError('Existing rule in {} for X-Bridge. Respect site policy, no change.'.format(key))
            mapped.add(entry[1:])
    missing = ['+' + service for service in SERVICES if service not in mapped]
    default = values.get('ad_gpo_default_right', 'deny').lower()
    if not missing or default == 'remote_interactive':
        print('Both PAM services use remote interactive rights. Check GPO rights, ad_access_filter and account status if login is denied.')
        return False
    if default != 'deny':
        raise PolicyError('Custom ad_gpo_default_right. Review unmapped service rights with the administrator.')
    if REMOTE in values:
        raise PolicyError('Keep the existing {} in [domain/{}]. After approval append only: {}'
                          .format(REMOTE, name, ', '.join(missing)))
    print('Unmapped under AD default deny. Proposed [domain/{}] {} = {}'
          .format(name, REMOTE, ', '.join(missing)))
    return True


def contents(name):
    return ('# Managed by xb-sssd-ad. Remove with xb-sssd-ad --remove --domain {0}\n'
            '[domain/{0}]\n{1} = +xbridge, +xbridge-session\n'.format(name, REMOTE)).encode('ascii')


def validate():
    try:
        proc = subprocess.run(['/usr/sbin/sssctl', 'config-check'], stdin=subprocess.DEVNULL,
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=30)
    except FileNotFoundError:
        raise PolicyError('Install sssd-tools for sssctl config-check.')
    if proc.returncode:
        raise PolicyError('SSSD validation failed. Run sudo sssctl config-check for details.')


def change(snippets, name, remove):
    """Publish a new root-only file without replacing one, or undo exactly our file."""
    path = snippets / ('90-xbridge-' + name + '.conf')
    data = contents(name)
    if remove:
        check_owner(path)
        if path.read_bytes() != data:
            raise PolicyError('Refusing to remove a modified file: {}'.format(path))
        path.unlink()
        print('Removed', path)
    else:
        validate()
        with tempfile.NamedTemporaryFile(dir=str(snippets), prefix='.xb-') as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
            os.link(f.name, str(path))
            try:
                validate()
            except BaseException:
                if os.path.samefile(f.name, str(path)):
                    path.unlink()
                raise
        print('Installed', path)
    print('SSSD has NOT been restarted. Keep an administrator session open. In a maintenance window run:')
    print('  sudo sssctl config-check && sudo systemctl restart sssd')
    print('  sudo /opt/xbridge/check-runtime.sh --auth USER CLIENT_IP')
    print('Then test a fresh password login and desktop startup.')


def run(root, args):
    # A subsequent site change can disable the domain or introduce a conflicting
    # option. Still allow rollback by explicit name, checking the exact file.
    if args.remove and args.domain is not None:
        if not DOMAIN.fullmatch(args.domain):
            raise PolicyError('Invalid domain name.')
        change(root / 'conf.d', args.domain, True)
        return 0
    domains = read_domains(root)
    if args.domain is not None:
        if args.domain not in domains:
            raise PolicyError('Select an active domain from: {}'.format(', '.join(sorted(domains))))
        domains = {args.domain: domains[args.domain]}
    if not domains:
        raise PolicyError('No active SSSD domain found. Check /etc/sssd and sssctl domain-list.')
    if (args.apply or args.remove) and len(domains) != 1:
        raise PolicyError('Multiple domains. Select one with --domain NAME.')
    status = 0
    for name, values in sorted(domains.items()):
        print('SSSD [domain/{}]'.format(name))
        if args.remove:
            change(root / 'conf.d', name, True)
            return 0
        try:
            needed = plan(name, values)
        except PolicyError as exc:
            if args.apply:
                raise
            print(exc)
            status = 1
            continue
        if needed:
            if args.apply:
                change(root / 'conf.d', name, False)
            else:
                print('If confirmed by SSSD logs and approved by the site administrator:')
                print('  sudo /opt/xbridge/xb-sssd-ad --domain {} --apply'.format(name))
                status = 1
    return status


def main():
    parser = argparse.ArgumentParser(description=__doc__ + ' Read-only unless --apply or --remove is given.',
                                     allow_abbrev=False)
    parser.add_argument('--domain', help='exact SSSD domain name, required for changes on multi-domain hosts')
    actions = parser.add_mutually_exclusive_group()
    actions.add_argument('--apply', action='store_true', help='add both services to AD remote interactive policy')
    actions.add_argument('--remove', action='store_true', help='remove the unchanged X-Bridge snippet')
    args = parser.parse_args()
    if os.geteuid() != 0:
        parser.error('Run as root to read the SSSD policy.')
    if not args.apply and not args.remove:
        return run(ROOT, args)
    check_owner(ROOT, directory=True)
    snippets = ROOT / 'conf.d'
    check_owner(snippets, directory=True)
    fd = os.open(str(snippets), os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        return run(ROOT, args)
    finally:
        os.close(fd)


if __name__ == '__main__':
    try:
        sys.exit(main())
    except (PolicyError, OSError, subprocess.TimeoutExpired) as error:
        sys.exit('xb-sssd-ad: {}'.format(error))
