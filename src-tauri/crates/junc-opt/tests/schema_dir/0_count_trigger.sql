-- Sorts before the table it watches, so loading it needs a second pass.
CREATE TRIGGER items_counted AFTER INSERT ON ITEMS BEGIN
    UPDATE owners SET item_count = item_count + 1 WHERE id = new.OWNER_ID;
END;
