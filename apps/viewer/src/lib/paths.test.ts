import { describe, expect, it } from 'vitest';
import { ancestors, archiveName, basename, foldAscii, isOpenable, isUrl, join, normalizeInput, parent, sameName } from './paths';
import { hexDump, size } from './format';

describe('paths', () => {
  it('names archives by file or URL', () => {
    expect(archiveName('/data/a.corfs')).toBe('a.corfs');
    expect(archiveName('C:\\data\\a.corfs')).toBe('a.corfs');
    expect(archiveName('https://h.example/d/a.corfs')).toBe('a.corfs');
    expect(archiveName('https://h.example/d/a.corfs?X-Amz-Signature=x/y')).toBe('a.corfs');
    expect(archiveName('https://h.example/d/%E5%9C%B0%E5%9B%B3.corfs')).toBe('地図.corfs');
    expect(archiveName('https://h.example/d/bad%E5.corfs')).toBe('bad%E5.corfs');
    expect(archiveName('https://h.example')).toBe('h.example');
    expect(archiveName('https://h.example/?q=1')).toBe('h.example');
    expect(isUrl('HTTPS://h/a')).toBe(true);
    expect(isUrl('s3://b/k')).toBe(true);
    expect(isUrl('/data/a.corfs')).toBe(false);
    expect(isUrl('C:\\a.corfs')).toBe(false);
  });

  it('normalizes typed input', () => {
    expect(normalizeInput('  /a/b/  ')).toBe('a/b');
    expect(normalizeInput('/')).toBe('');
    expect(normalizeInput('')).toBe('');
    expect(normalizeInput('地図/東京.txt')).toBe('地図/東京.txt');
    // Left for the backend to reject, not silently "fixed".
    expect(normalizeInput('a//b')).toBe('a//b');
    expect(normalizeInput('a/../b')).toBe('a/../b');
  });

  it('joins and splits', () => {
    expect(join('', 'a')).toBe('a');
    expect(join('a/b', 'c')).toBe('a/b/c');
    expect(parent('a/b/c')).toBe('a/b');
    expect(parent('a')).toBe('');
    expect(basename('a/b/c.png')).toBe('c.png');
    expect(basename('c')).toBe('c');
    expect(ancestors('')).toEqual(['']);
    expect(ancestors('a/b/c')).toEqual(['', 'a', 'a/b', 'a/b/c']);
  });

  it('folds ASCII only, as the format does', () => {
    expect(foldAscii('Map/ROADS.Shp')).toBe('map/roads.shp');
    expect(foldAscii('ÄÖ Ｚ')).toBe('ÄÖ Ｚ');
    expect(sameName('README', 'readme', true)).toBe(true);
    expect(sameName('README', 'readme', false)).toBe(false);
  });
});

describe('format', () => {
  it('sizes', () => {
    expect(size(0)).toBe('0 B');
    expect(size(1023)).toBe('1,023 B');
    expect(size(1536)).toBe('1.5 KB');
    expect(size(5 * 1024 ** 3)).toBe('5.0 GB');
  });

  it('hex dump', () => {
    const d = hexDump(new Uint8Array([0x41, 0x00, 0x7f, 0x42]));
    expect(d).toBe('00000000  41 00 7f 42' + ' '.repeat(3 * 12 + 1) + '  A..B');
    expect(hexDump(new Uint8Array(17)).split('\n')).toHaveLength(2);
  });
});

describe('isOpenable', () => {
  it('opens archives and collection manifests, not folders or other files', () => {
    expect(isOpenable('/d/a.corfs')).toBe(true);
    expect(isOpenable('C:\\d\\A.CORFS')).toBe(true);
    expect(isOpenable('/d/world.corfs.json')).toBe(true);
    expect(isOpenable('/d/m.JSON')).toBe(true);
    expect(isOpenable('/d/photos-2024')).toBe(false);
    expect(isOpenable('/d/a.corfs.zip')).toBe(false);
    expect(isOpenable('/d/json')).toBe(false);
  });
});
