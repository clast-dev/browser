(() => {
  const link = document.querySelector(
    'link[rel~="search" i][type="application/opensearchdescription+xml" i][href]'
  );
  return link ? JSON.stringify({ page: document.URL, href: link.href }) : '';
})()
