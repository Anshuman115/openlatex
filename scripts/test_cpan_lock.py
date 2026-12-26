import unittest

from lock_biber_runtime import LockError, distribution_order


class CpanDependencyOrderTests(unittest.TestCase):
    def test_a_transitive_native_dependency_is_built_before_its_consumers(self):
        records = {
            "Biber": {"dependencies": ["XML-LibXML", "Text-BibTeX"]},
            "Text-BibTeX": {"dependencies": ["ExtUtils-LibBuilder"]},
            "XML-LibXML": {"dependencies": ["Alien-Libxml2"]},
            "Alien-Libxml2": {"dependencies": []},
            "ExtUtils-LibBuilder": {"dependencies": []},
        }
        order = distribution_order(records)
        self.assertLess(order.index("Alien-Libxml2"), order.index("XML-LibXML"))
        self.assertLess(order.index("ExtUtils-LibBuilder"), order.index("Text-BibTeX"))
        self.assertLess(order.index("XML-LibXML"), order.index("Biber"))
        self.assertLess(order.index("Text-BibTeX"), order.index("Biber"))

    def test_a_missing_distribution_cannot_be_silently_omitted_from_the_build(self):
        with self.assertRaises(LockError):
            distribution_order({"Biber": {"dependencies": ["Missing-Dependency"]}})

    def test_a_dependency_cycle_is_reported_instead_of_building_a_partial_runtime(self):
        with self.assertRaises(LockError):
            distribution_order({
                "First": {"dependencies": ["Second"]},
                "Second": {"dependencies": ["First"]},
            })


if __name__ == "__main__":
    unittest.main()
