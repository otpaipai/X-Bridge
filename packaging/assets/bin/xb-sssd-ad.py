#!/usr/bin/python3 -I
"""Inspect AD remote logon rights for the packaged PAM services (Python 3.6+)."""
import argparse
import configparser
from contextlib import contextmanager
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


def local_sssd_account():
    """Only the local service account, never a same-named AD/NIS identity."""
    with open('/etc/passwd', 'rb') as passwd:
        accounts = [line.split(b':', 4) for line in passwd if line.startswith(b'sssd:')]
    if len(accounts) != 1:
        return None
    entry = accounts[0]
    if len(entry) != 5 or not entry[2].isdigit() or not entry[3].isdigit():
        return None
    return int(entry[2]), int(entry[3])


def check_owner(path, st, directory=False, service=None):
    # EL8 packages can ship sssd:sssd 0700 and 0711 directories. This
    # exception applies only to directories, never to configuration files.
    owner_ok = st.st_uid == os.geteuid() or (directory and (st.st_uid, st.st_gid) == service)
    expected = stat.S_ISDIR if directory else stat.S_ISREG
    if not expected(st.st_mode) or not owner_ok or st.st_mode & (0o022 if directory else 0o077):
        raise PolicyError('Check ownership, permissions or symlink at {} (uid={}, gid={}, mode={:04o})'
                          .format(path, st.st_uid, st.st_gid, stat.S_IMODE(st.st_mode)))


@contextmanager
def checked_dir(path, service, parent=None, optional=False):
    # Pin both directory levels. Keep all config access relative to checked
    # file descriptors even when the service account owns the parent.
    name = str(path) if parent is None else path.name
    try:
        fd = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
    except FileNotFoundError:
        if not optional:
            raise
        yield None
        return
    try:
        check_owner(path, os.fstat(fd), directory=True, service=service)
        yield fd
    finally:
        os.close(fd)


@contextmanager
def checked_file(parent, path):
    # Refuse non-regular entries before opening, and check the actual open
    # file again, so a concurrent replacement cannot change what we read.
    check_owner(path, os.stat(path.name, dir_fd=parent, follow_symlinks=False))
    fd = os.open(path.name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
    with os.fdopen(fd, 'rb') as stream:
        check_owner(path, os.fstat(fd))
        yield stream


def read_domains(root, root_fd, snippets_fd):
    """Read only the relevant, unambiguous subset. Never print SSSD file contents."""
    paths = [(root_fd, root / 'sssd.conf')] if 'sssd.conf' in os.listdir(root_fd) else []
    if snippets_fd is not None:
        paths += [(snippets_fd, root / 'conf.d' / name)
                  for name in sorted(os.listdir(snippets_fd))
                  if name.endswith('.conf') and not name.startswith('.')]
    settings = {}
    for parent, path in paths:
        ini = configparser.RawConfigParser(delimiters=('=',), empty_lines_in_values=False)
        try:
            with checked_file(parent, path) as f:
                # SSSD accepts indented keys. Do not let ConfigParser interpret
                # one as a continuation of the previous (possibly unrelated) key.
                ini.read_file((line.decode('utf-8').lstrip() for line in f), source=str(path))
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


def systemctl(*args):
    proc = subprocess.run(['/usr/bin/systemctl', *args, 'sssd.service'], stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE, timeout=120)
    if proc.returncode:
        raise PolicyError('systemctl {} sssd.service failed.'.format(' '.join(args)))
    return proc.stdout.strip()


def restart_sssd():
    systemctl('restart')
    systemctl('is-active', '--quiet')


def unlink_own_file(parent, name, stream):
    st = os.stat(name, dir_fd=parent, follow_symlinks=False)
    if not os.path.samestat(st, os.fstat(stream.fileno())):
        raise PolicyError('Refusing to remove a replaced file: {}'.format(name))
    os.unlink(name, dir_fd=parent)


def change(snippets, fd, name, remove, activate=False):
    """Publish a new root-only file without replacing one, or undo exactly our file."""
    path = snippets / ('90-xbridge-' + name + '.conf')
    data = contents(name)
    if remove:
        with checked_file(fd, path) as f:
            if f.read(len(data) + 1) != data:
                raise PolicyError('Refusing to remove a modified file: {}'.format(path))
            unlink_own_file(fd, path.name, f)
        print('Removed', path)
    else:
        validate()
        restart = False
        if activate:
            raw = systemctl('show', '--property=ActiveState')
            state = raw[len(b'ActiveState='):] if raw.startswith(b'ActiveState=') else raw
            if state not in (b'active', b'inactive'):
                raise PolicyError('SSSD is not in a stable state. No policy change.')
            restart = state == b'active'
        with tempfile.NamedTemporaryFile(dir='/proc/self/fd/{}'.format(fd), prefix='.xb-') as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
            # Publish the open inode, not a name that the directory owner can swap.
            os.link('/proc/self/fd/{}'.format(f.fileno()), path.name, dst_dir_fd=fd,
                    follow_symlinks=True)
            restarting = False
            try:
                validate()
                if restart:
                    restarting = True
                    restart_sssd()
            except BaseException:
                unlink_own_file(fd, path.name, f)
                if restarting:
                    print('SSSD activation failed. Removed the new mapping. Restoring SSSD.', file=sys.stderr)
                    try:
                        restart_sssd()
                    except (OSError, PolicyError, subprocess.TimeoutExpired) as exc:
                        raise PolicyError('SSSD recovery failed. Check systemctl status sssd immediately.') from exc
                    print('SSSD is active again with the previous configuration.', file=sys.stderr)
                raise
        print('Installed', path)
        if activate:
            if restart:
                print('X-Bridge SSSD mapping installed. SSSD restarted and active.')
            else:
                print('SSSD was inactive. Mapping will take effect on the next SSSD start.')
            return
    print('SSSD has NOT been restarted. Keep an administrator session open. In a maintenance window run:')
    print('  sudo sssctl config-check && sudo systemctl restart sssd')
    print('  sudo /opt/xbridge/check-runtime.sh --auth USER CLIENT_IP')
    print('Then test a fresh password login and desktop startup.')


def run(root, args):
    service = local_sssd_account()
    modifying = args.apply or args.activate or args.remove
    with checked_dir(root, service) as root_fd:
        with checked_dir(root / 'conf.d', service, root_fd, optional=not modifying) as snippets_fd:
            if modifying:
                fcntl.flock(snippets_fd, fcntl.LOCK_EX)
            return inspect_domains(root, root_fd, snippets_fd, args)


def inspect_domains(root, root_fd, snippets_fd, args):
    # A subsequent site change can disable the domain or introduce a conflicting
    # option. Still allow rollback by explicit name, checking the exact file.
    if args.remove and args.domain is not None:
        if not DOMAIN.fullmatch(args.domain):
            raise PolicyError('Invalid domain name.')
        change(root / 'conf.d', snippets_fd, args.domain, True)
        return 0
    domains = read_domains(root, root_fd, snippets_fd)
    if args.domain is not None:
        if args.domain not in domains:
            raise PolicyError('Select an active domain from: {}'.format(', '.join(sorted(domains))))
        domains = {args.domain: domains[args.domain]}
    if not domains:
        raise PolicyError('No active SSSD domain found. Check /etc/sssd and sssctl domain-list.')
    apply = args.apply or args.activate
    if (apply or args.remove) and len(domains) != 1:
        raise PolicyError('Multiple domains. Select one with --domain NAME.')
    status = 0
    for name, values in sorted(domains.items()):
        print('SSSD [domain/{}]'.format(name))
        if args.remove:
            change(root / 'conf.d', snippets_fd, name, True)
            return 0
        try:
            needed = plan(name, values)
        except PolicyError as exc:
            if apply:
                raise
            print(exc)
            status = 1
            continue
        if needed:
            if apply:
                change(root / 'conf.d', snippets_fd, name, False, activate=args.activate)
            else:
                print('If confirmed by SSSD logs and approved by the site administrator:')
                print('  sudo /opt/xbridge/xb-sssd-ad --domain {} --apply'.format(name))
                status = 1
    return status


def main():
    parser = argparse.ArgumentParser(description=__doc__ + ' Read-only by default.',
                                     allow_abbrev=False)
    parser.add_argument('--domain', help='exact SSSD domain name, required for changes on multi-domain hosts')
    actions = parser.add_mutually_exclusive_group()
    actions.add_argument('--apply', action='store_true', help='add both services to AD remote interactive policy')
    actions.add_argument('--apply-and-restart', dest='activate', action='store_true',
                         help='apply and restart an active SSSD only if a new mapping was added')
    actions.add_argument('--remove', action='store_true', help='remove the unchanged X-Bridge snippet')
    args = parser.parse_args()
    if os.geteuid() != 0:
        parser.error('Run as root to read the SSSD policy.')
    return run(ROOT, args)


if __name__ == '__main__':
    try:
        sys.exit(main())
    except (PolicyError, OSError, subprocess.TimeoutExpired) as error:
        sys.exit('xb-sssd-ad: {}'.format(error))
