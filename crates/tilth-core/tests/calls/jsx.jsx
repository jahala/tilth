function Row() { return null; }
function Table() {
  const row = <Row/>; // calls Row in Table (an element alone)
  const rows = <Row>text</Row>; // calls Row in Table (an element around others)
  const other = <books.Row size="2"/>; // calls Row in Table (an element through a module)
  const host = <table/>; // names table (an element of the page)
  return rows;
}
