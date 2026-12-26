import { mkdir, readFile, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { crawlerFiles, docs, main, homeHead, llmsIndex } from './discovery.mjs';
import { readEdition, markdownFor } from './content.mjs';
import { renderPage } from './render.mjs';

async function writeFiles(directory, files) {
  await mkdir(directory, { recursive: true });
  await Promise.all(Object.entries(files).map(([name, data]) => writeFile(path.join(directory, name), data)));
}

export async function buildDocs(output, catalog) {
  const editions = await Promise.all(['en', 'zh'].map(locale => readEdition(locale, catalog)));
  const site = path.join(output, 'site');
  const urls = [];
  const llms = llmsIndex(editions, catalog.origin);
  for (const edition of editions) {
    for (const page of [edition.home, ...edition.pages, ...edition.articles]) {
      await writeFiles(path.join(site, page.path), {
        'index.html': renderPage(edition, page, catalog.origin),
        'index.md': markdownFor(page),
      });
      urls.push(docs + page.path);
    }
  }
  const styles = await Promise.all([
    import.meta.resolve('@openbitfun/design-tokens/tokens.css'),
    import.meta.resolve('@openbitfun/theme-openbitfun/themes.css'),
    './style.css',
  ].map(file => readFile(new URL(file, import.meta.url), 'utf8')));
  await writeFiles(site, {
    ...crawlerFiles(docs, urls, llms),
    'docs.css': styles.join('\n'),
    'mark.png': await readFile(new URL('../../assets/brand/source/openbitfun-app-mark.png', import.meta.url)),
  });
  await writeFiles(path.join(output, 'main'), crawlerFiles(main,
    ['/', '/zh', '/download', '/zh/download'].map(route => main + route), llms));
  for (const { locale } of editions) {
    const fragment = homeHead(locale);
    // A quoted Nginx replacement still interpolates variables. Keep this a literal.
    if (fragment.includes('$')) throw new Error('Unexpected Nginx variable in homepage metadata');
    const replacement = fragment.replaceAll('\\', '\\\\').replaceAll("'", "\\'");
    await writeFiles(output, {
      ['head.' + locale + '.html']: fragment,
      ['head.' + locale + '.conf']: "sub_filter '</head>' '" + replacement + "</head>';\n",
    });
  }
  process.stdout.write('Built OpenBitFun Docs with ' + urls.length + ' HTML pages and Markdown equivalents.\n');
}
