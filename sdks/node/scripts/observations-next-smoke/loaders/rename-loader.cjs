// An app's own loader that renames a function and marks that it ran. It skips
// quoted occurrences of the name, so the guard's recorded symbol shows whether
// the guard saw the original source (`oldPlanner`) or this loader's output.
module.exports = function renameLoader(source) {
  return source
    .replace(/(?<!")\boldPlanner\b(?!")/g, 'newPlanner')
    .replace("'loader-did-not-run'", "'loader-ran'");
};
