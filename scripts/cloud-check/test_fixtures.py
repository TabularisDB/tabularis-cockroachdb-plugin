import unittest
from unittest.mock import Mock, call, patch

from fixtures import smoke_fixtures


class FixtureTest(unittest.TestCase):
    def setUp(self):
        self.token = patch("fixtures.uuid4")
        self.addCleanup(self.token.stop)
        self.token.start().return_value.hex = "abc"
        self.ok = {"result": {}}
        self.collision = {"error": {"message": "already exists"}}

    def test_table_collision_does_not_drop_anything(self):
        query = Mock(return_value=self.collision)
        with smoke_fixtures(query, Mock()) as names:
            self.assertIsNone(names)
        query.assert_called_once_with("CREATE TABLE public.cloud_chk_t_abc (id INT PRIMARY KEY, v STRING)")

    def test_function_collision_drops_only_created_table(self):
        query = Mock(side_effect=[self.ok, self.collision, self.ok])
        with smoke_fixtures(query, Mock()) as names:
            self.assertIsNone(names)
        self.assertEqual(query.call_count, 3)
        self.assertEqual(query.call_args, call("DROP TABLE public.cloud_chk_t_abc"))

    def test_error_during_checks_still_cleans_up(self):
        query = Mock(return_value=self.ok)
        with self.assertRaisesRegex(RuntimeError, "check failed"):
            with smoke_fixtures(query, Mock()) as names:
                self.assertEqual(names, ("cloud_chk_t_abc", "cloud_chk_f_abc"))
                raise RuntimeError("check failed")
        self.assertEqual(query.call_args_list[-2:], [
            call("DROP FUNCTION public.cloud_chk_f_abc(INT)"),
            call("DROP TABLE public.cloud_chk_t_abc"),
        ])


if __name__ == "__main__":
    unittest.main()
