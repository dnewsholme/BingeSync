(function () {
  var p = window.location.pathname;
  if (/^\/(?!\/)/.test(p) && !p.includes('\\') && !p.endsWith('/') && !p.includes('.')) {
    window.location.replace(p + '/' + window.location.search + window.location.hash);
  }
})();
